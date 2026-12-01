use std::alloc::{GlobalAlloc, Layout, System};
use std::iter::zip;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::{array, mem};

use bytemuck::allocation::cast_vec;
use bytemuck::{Zeroable, cast_slice, cast_slice_mut};
use itertools::{Itertools, izip};
use num_traits::Zero;
#[cfg(feature = "parallel")]
use rayon::prelude::*;

use super::SimdBackend;
use super::cm31::PackedCM31;
use super::m31::{N_LANES, PackedBaseField};
use super::qm31::{PackedQM31, PackedSecureField};
use super::very_packed_m31::{
    N_VERY_PACKED_ELEMS, VeryPackedBaseField, VeryPackedQM31, VeryPackedSecureField,
};
use crate::core::fields::cm31::CM31;
use crate::core::fields::m31::{BaseField, P};
use crate::core::fields::qm31::{SECURE_EXTENSION_DEGREE, SecureField};
use crate::prover::backend::{Column, CpuBackend};
use crate::prover::secure_column::SecureColumnByCoords;

#[cfg(unix)]
unsafe extern "C" {
    #[cfg(target_os = "linux")]
    fn madvise(
        addr: *mut core::ffi::c_void,
        length: usize,
        advice: core::ffi::c_int,
    ) -> core::ffi::c_int;
    fn mmap(
        addr: *mut core::ffi::c_void,
        length: usize,
        prot: core::ffi::c_int,
        flags: core::ffi::c_int,
        fd: core::ffi::c_int,
        offset: i64,
    ) -> *mut core::ffi::c_void;
    fn munmap(addr: *mut core::ffi::c_void, length: usize) -> core::ffi::c_int;
    /// glibc: hands the free pages of every malloc arena back to the kernel; thread-safe.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    safe fn malloc_trim(pad: usize) -> core::ffi::c_int;
}

/// Hands the memory that the system allocator holds free back to the kernel. Blocks below the
/// large-block cache's 1 MiB live in glibc's per-thread arenas, where a phase's freed temporaries
/// stay resident as holes under every later phase: about 0.4 GB after a Cairo proof. One call at
/// the end of a leg, not per free, so the next leg pays a few page faults, not system calls on
/// every allocation. A no-op off glibc.
pub fn trim_heap() {
    if HOLD_TRIMS.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    trim_heap_now();
}

pub fn trim_heap_now() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    malloc_trim(0);
}

static HOLD_TRIMS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn hold_trims(hold: bool) {
    HOLD_TRIMS.store(hold, std::sync::atomic::Ordering::Relaxed);
}

/// Runs `f` with [`trim_heap`] beside it on rayon's pool, so that the trim, which walks every
/// arena and hands its free pages back one system call at a time (about 70 ms over a privacy
/// proof, on one core while the others waited), overlaps `f` instead of running ahead of it.
pub fn beside_trim_heap<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    #[cfg(feature = "parallel")]
    return rayon::join(f, trim_heap).0;
    #[cfg(not(feature = "parallel"))]
    {
        trim_heap();
        f()
    }
}

/// Advises the kernel about a large buffer: `MADV_HUGEPAGE` on the whole pages it covers, so that
/// transparent huge pages back it where the kernel allows them, and with `populate` also
/// `MADV_POPULATE_WRITE`, which maps all of its pages in one call instead of one fault per page.
/// Hints only: a no-op off Linux, for buffers below 2 MiB, and when the kernel declines.
pub(crate) fn advise_pages<T>(data: &[T], populate: bool) {
    const MADV_HUGEPAGE: core::ffi::c_int = 14;
    const MADV_POPULATE_WRITE: core::ffi::c_int = 23;
    let (start, len) = whole_pages(data.as_ptr() as usize, std::mem::size_of_val(data));
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let advised = LIVE_ANONYMOUS_BLOCKS.contains(data.as_ptr() as usize);
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let advised = false;
    if !advised {
        advise_range(start, len, MADV_HUGEPAGE);
    }
    if populate {
        populate_parallel(start, len, MADV_POPULATE_WRITE);
    }
}

fn populate_parallel(start: usize, len: usize, advice: core::ffi::c_int) {
    const CHUNK: usize = 1 << 21;
    #[cfg(feature = "parallel")]
    if len >= 8 * CHUNK {
        let (base, end) = (start & !(CHUNK - 1), start + len);
        (0..(end - base).div_ceil(CHUNK)).into_par_iter().with_max_len(4).for_each(|i| {
            let s = (base + i * CHUNK).max(start);
            advise_range(s, (base + (i + 1) * CHUNK).min(end) - s, advice);
        });
        return;
    }
    advise_range(start, len, advice);
}

/// Tells the kernel that the spare capacity of a buffer (the part past its length, which holds
/// nothing the program reads before writing it again) need not stay resident: `MADV_DONTNEED`
/// on the whole pages it covers, which frees them now and maps zero pages back on the next
/// touch. A hint with the same scope as [`advise_pages`].
pub(crate) fn release_pages<T>(spare: &[std::mem::MaybeUninit<T>]) {
    const MADV_DONTNEED: core::ffi::c_int = 4;
    let (start, len) = whole_pages(spare.as_ptr() as usize, std::mem::size_of_val(spare));
    advise_range(start, len, MADV_DONTNEED);
}

pub fn populate_range(start: usize, len: usize) {
    const PAGE: usize = 4096;
    const MADV_POPULATE_WRITE: core::ffi::c_int = 23;
    let first = (start + PAGE - 1) & !(PAGE - 1);
    let end = (start + len) & !(PAGE - 1);
    if end > first {
        advise_range(first, end - first, MADV_POPULATE_WRITE);
    }
}

/// The whole 4 KiB pages inside `[addr, addr + bytes)`, or an empty range for a buffer below
/// 2 MiB, which is not worth a system call.
fn whole_pages(addr: usize, bytes: usize) -> (usize, usize) {
    const PAGE: usize = 4096;
    if bytes < 1 << 21 {
        return (0, 0);
    }
    let start = (addr + PAGE - 1) & !(PAGE - 1);
    let end = (addr + bytes) & !(PAGE - 1);
    (start, end.saturating_sub(start))
}

/// `madvise` on a page-aligned range; a no-op off Linux, for an empty range, and when the kernel
/// declines (the advice is a hint and the program is correct without it).
fn advise_range(start: usize, len: usize, advice: core::ffi::c_int) {
    #[cfg(target_os = "linux")]
    {
        if len > 0 {
            unsafe {
                madvise(start as *mut core::ffi::c_void, len, advice);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (start, len, advice);
    }
}

/// An efficient structure for storing and operating on a arbitrary number of [`BaseField`] values.
#[derive(Clone, Debug)]
pub struct BaseColumn {
    pub data: Vec<PackedBaseField>,
    /// The number of [`BaseField`]s in the vector.
    pub length: usize,
}

impl BaseColumn {
    /// Extracts a slice containing the entire vector of [`BaseField`]s.
    pub fn as_slice(&self) -> &[BaseField] {
        &cast_slice(&self.data)[..self.length]
    }

    /// Extracts a mutable slice containing the entire vector of [`BaseField`]s.
    pub fn as_mut_slice(&mut self) -> &mut [BaseField] {
        &mut cast_slice_mut(&mut self.data)[..self.length]
    }

    pub fn into_cpu_vec(mut self) -> Vec<BaseField> {
        let capacity = self.data.capacity() * N_LANES;
        let length = self.length;
        let ptr = self.data.as_mut_ptr() as *mut BaseField;
        let res = unsafe { Vec::from_raw_parts(ptr, length, capacity) };
        mem::forget(self);
        res
    }

    pub fn from_cpu(values: &[BaseField]) -> Self {
        values.iter().copied().collect()
    }

    pub const fn from_simd(values: Vec<PackedBaseField>) -> Self {
        Self { length: values.len() * N_LANES, data: values }
    }

    /// Returns a vector of `BaseColumnMutSlice`s, each mutably owning
    /// `chunk_size` `PackedBaseField`s (i.e, `chuck_size` * `N_LANES` elements).
    pub fn chunks_mut(&mut self, chunk_size: usize) -> Vec<BaseColumnMutSlice<'_>> {
        self.data.chunks_mut(chunk_size).map(BaseColumnMutSlice).collect_vec()
    }

    pub fn chunks(&self, chunk_size: usize) -> Vec<BaseColumnSlice<'_>> {
        self.data.chunks(chunk_size).map(BaseColumnSlice).collect_vec()
    }

    pub fn into_secure_column(self) -> SecureColumn {
        let length = self.len();
        let data = self.data.into_iter().map(PackedSecureField::from).collect();
        SecureColumn { data, length }
    }
}

impl Column<BaseField> for BaseColumn {
    fn zeros(length: usize) -> Self {
        let data = vec![PackedBaseField::zeroed(); length.div_ceil(N_LANES)];
        advise_pages(&data, false);
        Self { data, length }
    }

    #[allow(clippy::uninit_vec)]
    unsafe fn uninitialized(length: usize) -> Self {
        let mut data = Vec::with_capacity(length.div_ceil(N_LANES));
        data.set_len(length.div_ceil(N_LANES));
        advise_pages(&data, false);
        Self { data, length }
    }

    fn to_cpu(&self) -> Vec<BaseField> {
        self.as_slice().to_vec()
    }

    fn from_fill(len: usize, fill: &dyn Fn(&mut [BaseField])) -> Self {
        let mut column = Self::zeros(len);
        fill(column.as_mut_slice());
        column
    }

    fn from_rows(len: usize, rows: &(dyn Fn(usize, &mut [BaseField]) + Sync)) -> Self {
        // Each block of rows is written into a buffer on the stack and packed into the column,
        // which receives every word once (no zeroed column first); the blocks run in parallel.
        const BLOCK_ROWS: usize = 1 << 10;
        const BLOCK_WORDS: usize = BLOCK_ROWS / N_LANES;
        if len % BLOCK_ROWS != 0 {
            return Self::from_fill(len, &|dst| rows(0, dst));
        }
        let block = |b: usize| -> [PackedBaseField; BLOCK_WORDS] {
            let mut values = [BaseField::zero(); BLOCK_ROWS];
            rows(b * BLOCK_ROWS, &mut values);
            array::from_fn(|w| PackedBaseField::from_array(array::from_fn(|i| values[w * N_LANES + i])))
        };
        #[cfg(feature = "parallel")]
        let blocks: Vec<[PackedBaseField; BLOCK_WORDS]> =
            (0..len / BLOCK_ROWS).into_par_iter().map(block).collect();
        #[cfg(not(feature = "parallel"))]
        let blocks: Vec<[PackedBaseField; BLOCK_WORDS]> =
            (0..len / BLOCK_ROWS).map(block).collect();
        Self::from_simd(blocks.into_flattened())
    }

    fn len(&self) -> usize {
        self.length
    }

    #[inline]
    fn at(&self, index: usize) -> BaseField {
        // The scalar form of `self.data[..].to_array()[..]`: `to_array` reduces every lane to
        // `[0, P)` as `min(x, x - P)`.
        let x = self.data[index / N_LANES].into_simd()[index % N_LANES];
        BaseField::from_u32_unchecked(x.min(x.wrapping_sub(P)))
    }

    fn set(&mut self, index: usize, value: BaseField) {
        let mut packed = self.data[index / N_LANES].to_array();
        packed[index % N_LANES] = value;
        self.data[index / N_LANES] = PackedBaseField::from_array(packed)
    }

    fn split_at_mid(mut self) -> (Self, Self) {
        let second = self.data.split_off(self.data.len() / 2);
        (
            Self { data: self.data, length: self.length / 2 },
            Self { data: second, length: self.length - self.length / 2 },
        )
    }

    fn truncate(&mut self, len: usize) -> bool {
        if len > self.length {
            return false;
        }
        self.data.truncate(len.div_ceil(N_LANES));
        self.length = len;
        true
    }

    #[allow(clippy::uninit_vec)]
    fn grow(&mut self, len: usize) -> bool {
        let n_vecs = len.div_ceil(N_LANES);
        if len < self.length || n_vecs > self.data.capacity() {
            return false;
        }
        // The new elements are left uninitialized, as by `uninitialized`: the caller writes them
        // before reading them.
        unsafe { self.data.set_len(n_vecs) };
        self.length = len;
        true
    }

    fn release_spare(&mut self) {
        release_pages(self.data.spare_capacity_mut());
    }

    fn release_zeroed_pages(&mut self) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            // Membership proves the exact allocation base is a live private anonymous mapping
            // from LargeBlockCache. A size or alignment test alone cannot establish that fact.
            let allocation_base = self.data.as_mut_ptr() as usize;
            if self.length < (1 << 21) / mem::size_of::<BaseField>()
                || !LIVE_ANONYMOUS_BLOCKS.contains(allocation_base)
            {
                return;
            }
            // Inspect only initialized logical words, not spare capacity or packed padding.
            // P is another field encoding of zero but is not the literal bytes restored by
            // MADV_DONTNEED, so it must not satisfy this check.
            let initialized_bytes = {
                let initialized = self.as_slice();
                if !initialized.iter().all(|value| value.0 == 0) {
                    return;
                }
                mem::size_of_val(initialized)
            };
            let (start, len) = whole_pages(allocation_base, initialized_bytes);
            // Exclusive ownership keeps the allocation live throughout membership, scanning,
            // and advice. Inward rounding excludes every byte outside the initialized slice.
            advise_range(start, len, 4);
        }
    }
}

impl FromIterator<BaseField> for BaseColumn {
    fn from_iter<I: IntoIterator<Item = BaseField>>(iter: I) -> Self {
        let mut chunks = iter.into_iter().array_chunks::<N_LANES>();
        let mut data = (&mut chunks).map(PackedBaseField::from_array).collect_vec();
        let mut length = data.len() * N_LANES;

        {
            let remainder = chunks.into_remainder();
            let rem = remainder.len();
            if rem > 0 {
                length += rem;
                let mut last = [BaseField::zero(); N_LANES];
                last[..rem].copy_from_slice(remainder.as_slice());
                data.push(PackedBaseField::from_array(last));
            }
        }

        Self { data, length }
    }
}

// A efficient structure for storing and operating on a arbitrary number of [`SecureField`] values.
#[derive(Clone, Debug)]
pub struct CM31Column {
    pub data: Vec<PackedCM31>,
    pub length: usize,
}

impl Column<CM31> for CM31Column {
    fn zeros(length: usize) -> Self {
        Self { data: vec![PackedCM31::zeroed(); length.div_ceil(N_LANES)], length }
    }

    #[allow(clippy::uninit_vec)]
    unsafe fn uninitialized(length: usize) -> Self {
        let mut data = Vec::with_capacity(length.div_ceil(N_LANES));
        data.set_len(length.div_ceil(N_LANES));
        Self { data, length }
    }

    fn to_cpu(&self) -> Vec<CM31> {
        self.data.iter().flat_map(|x| x.to_array()).take(self.length).collect()
    }

    fn len(&self) -> usize {
        self.length
    }

    fn at(&self, index: usize) -> CM31 {
        self.data[index / N_LANES].to_array()[index % N_LANES]
    }

    fn set(&mut self, index: usize, value: CM31) {
        let mut packed = self.data[index / N_LANES].to_array();
        packed[index % N_LANES] = value;
        self.data[index / N_LANES] = PackedCM31::from_array(packed)
    }
    fn split_at_mid(mut self) -> (Self, Self) {
        let second = self.data.split_off(self.data.len() / 2);
        (
            Self { data: self.data, length: self.length / 2 },
            Self { data: second, length: self.length - self.length / 2 },
        )
    }
}

impl FromIterator<CM31> for CM31Column {
    fn from_iter<I: IntoIterator<Item = CM31>>(iter: I) -> Self {
        let mut chunks = iter.into_iter().array_chunks::<N_LANES>();
        let mut data = (&mut chunks).map(PackedCM31::from_array).collect_vec();
        let mut length = data.len() * N_LANES;

        {
            let remainder = chunks.into_remainder();
            let rem = remainder.len();
            if rem > 0 {
                length += rem;
                let mut last = [CM31::zero(); N_LANES];
                last[..rem].copy_from_slice(remainder.as_slice());
                data.push(PackedCM31::from_array(last));
            }
        }

        Self { data, length }
    }
}

impl FromIterator<PackedCM31> for CM31Column {
    fn from_iter<I: IntoIterator<Item = PackedCM31>>(iter: I) -> Self {
        let data = (&mut iter.into_iter()).collect_vec();
        let length = data.len() * N_LANES;

        Self { data, length }
    }
}

/// A mutable slice of a BaseColumn.
pub struct BaseColumnMutSlice<'a>(pub &'a mut [PackedBaseField]);

impl BaseColumnMutSlice<'_> {
    pub fn at(&self, index: usize) -> BaseField {
        self.0[index / N_LANES].to_array()[index % N_LANES]
    }

    pub fn set(&mut self, index: usize, value: BaseField) {
        let mut packed = self.0[index / N_LANES].to_array();
        packed[index % N_LANES] = value;
        self.0[index / N_LANES] = PackedBaseField::from_array(packed)
    }
}

pub struct BaseColumnSlice<'a>(pub &'a [PackedBaseField]);

pub struct VeryPackedBaseColumnMutSlice<'a>(pub &'a mut [VeryPackedBaseField]);

/// An efficient structure for storing and operating on a arbitrary number of [`SecureField`]
/// values.
#[derive(Clone, Debug)]
pub struct SecureColumn {
    pub data: Vec<PackedSecureField>,
    /// The number of [`SecureField`]s in the vector.
    pub length: usize,
}

impl SecureColumn {
    // Separates a single column of `PackedSecureField` elements into `SECURE_EXTENSION_DEGREE` many
    // `PackedBaseField` coordinate columns.
    pub fn into_secure_column_by_coords(self) -> SecureColumnByCoords<SimdBackend> {
        if self.len() < N_LANES {
            return self.to_cpu().into_iter().collect();
        }

        let length = self.length;
        let packed_length = self.data.len();
        let mut columns = array::from_fn(|_| Vec::with_capacity(packed_length));

        for v in self.data {
            let packed_coords = v.into_packed_m31s();
            zip(&mut columns, packed_coords).for_each(|(col, packed_coord)| col.push(packed_coord));
        }

        SecureColumnByCoords { columns: columns.map(|col| BaseColumn { data: col, length }) }
    }
}

impl Column<SecureField> for SecureColumn {
    fn zeros(length: usize) -> Self {
        Self { data: vec![PackedSecureField::zeroed(); length.div_ceil(N_LANES)], length }
    }

    #[allow(clippy::uninit_vec)]
    unsafe fn uninitialized(length: usize) -> Self {
        let mut data = Vec::with_capacity(length.div_ceil(N_LANES));
        data.set_len(length.div_ceil(N_LANES));
        Self { data, length }
    }

    fn to_cpu(&self) -> Vec<SecureField> {
        self.data.iter().flat_map(|x| x.to_array()).take(self.length).collect()
    }

    fn len(&self) -> usize {
        self.length
    }

    fn at(&self, index: usize) -> SecureField {
        self.data[index / N_LANES].to_array()[index % N_LANES]
    }

    fn set(&mut self, index: usize, value: SecureField) {
        let mut packed = self.data[index / N_LANES].to_array();
        packed[index % N_LANES] = value;
        self.data[index / N_LANES] = PackedSecureField::from_array(packed)
    }
    fn split_at_mid(mut self) -> (Self, Self) {
        let second = self.data.split_off(self.data.len() / 2);
        (
            Self { data: self.data, length: self.length / 2 },
            Self { data: second, length: self.length - self.length / 2 },
        )
    }
}

impl FromIterator<SecureField> for SecureColumn {
    fn from_iter<I: IntoIterator<Item = SecureField>>(iter: I) -> Self {
        let mut chunks = iter.into_iter().array_chunks::<N_LANES>();
        let mut data = (&mut chunks).map(PackedSecureField::from_array).collect_vec();
        let mut length = data.len() * N_LANES;

        {
            let remainder = chunks.into_remainder();
            let rem = remainder.len();
            if rem > 0 {
                length += rem;
                let mut last = [SecureField::zero(); N_LANES];
                last[..rem].copy_from_slice(remainder.as_slice());
                data.push(PackedSecureField::from_array(last));
            }
        }

        Self { data, length }
    }
}

impl FromIterator<PackedSecureField> for SecureColumn {
    fn from_iter<I: IntoIterator<Item = PackedSecureField>>(iter: I) -> Self {
        let data = iter.into_iter().collect_vec();
        let length = data.len() * N_LANES;
        Self { data, length }
    }
}

/// A mutable slice of a SecureColumnByCoords.
pub struct SecureColumnByCoordsMutSlice<'a>(pub [BaseColumnMutSlice<'a>; SECURE_EXTENSION_DEGREE]);

impl<'a> SecureColumnByCoordsMutSlice<'a> {
    pub const fn len(&self) -> usize {
        self.0[0].0.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.0[0].0.is_empty()
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn packed_at(&self, vec_index: usize) -> PackedSecureField {
        PackedQM31([
            PackedCM31([
                *self.0[0].0.get_unchecked(vec_index),
                *self.0[1].0.get_unchecked(vec_index),
            ]),
            PackedCM31([
                *self.0[2].0.get_unchecked(vec_index),
                *self.0[3].0.get_unchecked(vec_index),
            ]),
        ])
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn set_packed(&mut self, vec_index: usize, value: PackedSecureField) {
        let PackedQM31([PackedCM31([a, b]), PackedCM31([c, d])]) = value;
        *self.0[0].0.get_unchecked_mut(vec_index) = a;
        *self.0[1].0.get_unchecked_mut(vec_index) = b;
        *self.0[2].0.get_unchecked_mut(vec_index) = c;
        *self.0[3].0.get_unchecked_mut(vec_index) = d;
    }

    /// # Safety
    ///
    /// all coordinate in `coords` must be have the same length.
    pub unsafe fn from_coordinates_unchecked<'b: 'a>(
        coords: [&'b mut [PackedBaseField]; SECURE_EXTENSION_DEGREE],
    ) -> Self {
        Self(coords.map(BaseColumnMutSlice))
    }
}

/// An immutable slice of a SecureColumnByCoords.
pub struct SecureColumnByCoordsSlice<'a>(pub [BaseColumnSlice<'a>; SECURE_EXTENSION_DEGREE]);

impl<'a> SecureColumnByCoordsSlice<'a> {
    pub const fn len(&self) -> usize {
        self.0[0].0.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.0[0].0.is_empty()
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn packed_at(&self, vec_index: usize) -> PackedSecureField {
        PackedQM31([
            PackedCM31([
                *self.0[0].0.get_unchecked(vec_index),
                *self.0[1].0.get_unchecked(vec_index),
            ]),
            PackedCM31([
                *self.0[2].0.get_unchecked(vec_index),
                *self.0[3].0.get_unchecked(vec_index),
            ]),
        ])
    }
}

/// A mutable slice of a SecureColumnByCoords.
pub struct VeryPackedSecureColumnByCoordsMutSlice<'a>(
    pub [VeryPackedBaseColumnMutSlice<'a>; SECURE_EXTENSION_DEGREE],
);

impl VeryPackedSecureColumnByCoordsMutSlice<'_> {
    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    #[inline]
    pub unsafe fn packed_at(&self, vec_index: usize) -> VeryPackedSecureField {
        VeryPackedQM31::from_very_packed_m31s(std::array::from_fn(|i| {
            *self.0[i].0.get_unchecked(vec_index)
        }))
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    #[inline]
    pub unsafe fn set_packed(&mut self, vec_index: usize, value: VeryPackedSecureField) {
        let [a, b, c, d] = value.into_very_packed_m31s();
        *self.0[0].0.get_unchecked_mut(vec_index) = a;
        *self.0[1].0.get_unchecked_mut(vec_index) = b;
        *self.0[2].0.get_unchecked_mut(vec_index) = c;
        *self.0[3].0.get_unchecked_mut(vec_index) = d;
    }
}

impl SecureColumnByCoords<SimdBackend> {
    pub const fn packed_len(&self) -> usize {
        self.columns[0].data.len()
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn packed_at(&self, vec_index: usize) -> PackedSecureField {
        PackedQM31([
            PackedCM31([
                *self.columns[0].data.get_unchecked(vec_index),
                *self.columns[1].data.get_unchecked(vec_index),
            ]),
            PackedCM31([
                *self.columns[2].data.get_unchecked(vec_index),
                *self.columns[3].data.get_unchecked(vec_index),
            ]),
        ])
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn set_packed(&mut self, vec_index: usize, value: PackedSecureField) {
        let PackedQM31([PackedCM31([a, b]), PackedCM31([c, d])]) = value;
        *self.columns[0].data.get_unchecked_mut(vec_index) = a;
        *self.columns[1].data.get_unchecked_mut(vec_index) = b;
        *self.columns[2].data.get_unchecked_mut(vec_index) = c;
        *self.columns[3].data.get_unchecked_mut(vec_index) = d;
    }

    pub fn to_vec(&self) -> Vec<SecureField> {
        izip!(
            self.columns[0].to_cpu(),
            self.columns[1].to_cpu(),
            self.columns[2].to_cpu(),
            self.columns[3].to_cpu(),
        )
        .map(|(a, b, c, d)| SecureField::from_m31_array([a, b, c, d]))
        .collect()
    }

    /// Returns a vector of `SecureColumnByCoordsMutSlice`s, each mutably owning
    /// `SECURE_EXTENSION_DEGREE` slices of `chunk_size` `PackedBaseField`s
    /// (i.e, `chuck_size` * `N_LANES` secure field elements, by coordinates).
    pub fn chunks_mut(
        &mut self,
        chunk_size: usize,
    ) -> impl ExactSizeIterator<Item = SecureColumnByCoordsMutSlice<'_>> {
        let [a, b, c, d] =
            self.columns.get_disjoint_mut([0, 1, 2, 3]).unwrap().map(|x| x.chunks_mut(chunk_size));
        izip!(a, b, c, d).map(|(a, b, c, d)| SecureColumnByCoordsMutSlice([a, b, c, d]))
    }

    #[cfg(feature = "parallel")]
    pub fn par_chunks_mut(
        &mut self,
        chunk_size: usize,
    ) -> impl IndexedParallelIterator<Item = SecureColumnByCoordsMutSlice<'_>> {
        let [a, b, c, d] = &mut self.columns;
        a.data
            .par_chunks_mut(chunk_size)
            .zip(b.data.par_chunks_mut(chunk_size))
            .zip(c.data.par_chunks_mut(chunk_size))
            .zip(d.data.par_chunks_mut(chunk_size))
            .map(|(((a, b), c), d)| {
                SecureColumnByCoordsMutSlice([
                    BaseColumnMutSlice(a),
                    BaseColumnMutSlice(b),
                    BaseColumnMutSlice(c),
                    BaseColumnMutSlice(d),
                ])
            })
    }

    #[cfg(feature = "parallel")]
    pub fn par_chunks(
        &self,
        chunk_size: usize,
    ) -> impl IndexedParallelIterator<Item = SecureColumnByCoordsSlice<'_>> {
        let [a, b, c, d] = &self.columns;
        a.data
            .par_chunks(chunk_size)
            .zip(b.data.par_chunks(chunk_size))
            .zip(c.data.par_chunks(chunk_size))
            .zip(d.data.par_chunks(chunk_size))
            .map(|(((a, b), c), d)| {
                SecureColumnByCoordsSlice([
                    BaseColumnSlice(a),
                    BaseColumnSlice(b),
                    BaseColumnSlice(c),
                    BaseColumnSlice(d),
                ])
            })
    }

    pub fn from_cpu(cpu: SecureColumnByCoords<CpuBackend>) -> Self {
        Self { columns: cpu.columns.map(|col| BaseColumn::from_cpu(&col)) }
    }
}

impl FromIterator<SecureField> for SecureColumnByCoords<SimdBackend> {
    fn from_iter<I: IntoIterator<Item = SecureField>>(iter: I) -> Self {
        let cpu_col = SecureColumnByCoords::<CpuBackend>::from_iter(iter);
        let columns = cpu_col.columns.map(|col| col.into_iter().collect());
        SecureColumnByCoords { columns }
    }
}

#[derive(Clone, Debug)]
pub struct VeryPackedBaseColumn {
    pub data: Vec<VeryPackedBaseField>,
    /// The number of [`BaseField`]s in the vector.
    pub length: usize,
}

impl VeryPackedBaseColumn {
    /// Transforms a `&BaseColumn` to a `&VeryPackedBaseColumn`.
    /// # Safety
    ///
    /// The resulting pointer does not update the underlying `data`'s length.
    pub const unsafe fn transform_under_ref(value: &BaseColumn) -> &Self {
        &*(std::ptr::addr_of!(*value) as *const VeryPackedBaseColumn)
    }

    pub fn chunks_mut(
        &mut self,
        chunk_size: usize,
    ) -> impl ExactSizeIterator<Item = VeryPackedBaseColumnMutSlice<'_>> {
        self.data.chunks_mut(chunk_size).map(VeryPackedBaseColumnMutSlice)
    }
}

impl From<BaseColumn> for VeryPackedBaseColumn {
    fn from(value: BaseColumn) -> Self {
        Self { data: cast_vec(value.data), length: value.length }
    }
}

impl From<VeryPackedBaseColumn> for BaseColumn {
    fn from(value: VeryPackedBaseColumn) -> Self {
        Self { data: cast_vec(value.data), length: value.length }
    }
}

impl FromIterator<BaseField> for VeryPackedBaseColumn {
    fn from_iter<I: IntoIterator<Item = BaseField>>(iter: I) -> Self {
        BaseColumn::from_iter(iter).into()
    }
}

impl Column<BaseField> for VeryPackedBaseColumn {
    fn zeros(length: usize) -> Self {
        BaseColumn::zeros(length).into()
    }

    #[allow(clippy::uninit_vec)]
    unsafe fn uninitialized(length: usize) -> Self {
        BaseColumn::uninitialized(length).into()
    }

    fn to_cpu(&self) -> Vec<BaseField> {
        self.data.iter().flat_map(|x| x.to_array()).take(self.length).collect()
    }

    fn len(&self) -> usize {
        self.length
    }

    fn at(&self, index: usize) -> BaseField {
        let chunk_size = N_LANES * N_VERY_PACKED_ELEMS;
        self.data[index / chunk_size].to_array()[index % chunk_size]
    }

    fn set(&mut self, index: usize, value: BaseField) {
        let chunk_size = N_LANES * N_VERY_PACKED_ELEMS;
        let mut packed = self.data[index / chunk_size].to_array();
        packed[index % chunk_size] = value;
        self.data[index / chunk_size] = VeryPackedBaseField::from_array(packed)
    }
    fn split_at_mid(mut self) -> (Self, Self) {
        let second = self.data.split_off(self.data.len() / 2);
        (
            Self { data: self.data, length: self.length / 2 },
            Self { data: second, length: self.length - self.length / 2 },
        )
    }
}

#[derive(Clone, Debug)]
pub struct VeryPackedSecureColumnByCoords {
    pub columns: [VeryPackedBaseColumn; SECURE_EXTENSION_DEGREE],
}

impl From<SecureColumnByCoords<SimdBackend>> for VeryPackedSecureColumnByCoords {
    fn from(value: SecureColumnByCoords<SimdBackend>) -> Self {
        Self {
            columns: value
                .columns
                .into_iter()
                .map(VeryPackedBaseColumn::from)
                .collect_vec()
                .try_into()
                .unwrap(),
        }
    }
}

impl From<VeryPackedSecureColumnByCoords> for SecureColumnByCoords<SimdBackend> {
    fn from(value: VeryPackedSecureColumnByCoords) -> Self {
        Self {
            columns: value
                .columns
                .into_iter()
                .map(BaseColumn::from)
                .collect_vec()
                .try_into()
                .unwrap(),
        }
    }
}

impl VeryPackedSecureColumnByCoords {
    pub const fn packed_len(&self) -> usize {
        self.columns[0].data.len()
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn packed_at(&self, vec_index: usize) -> VeryPackedSecureField {
        VeryPackedSecureField::from_fn(|i| {
            PackedQM31([
                PackedCM31([
                    self.columns[0].data.get_unchecked(vec_index).0[i],
                    self.columns[1].data.get_unchecked(vec_index).0[i],
                ]),
                PackedCM31([
                    self.columns[2].data.get_unchecked(vec_index).0[i],
                    self.columns[3].data.get_unchecked(vec_index).0[i],
                ]),
            ])
        })
    }

    /// # Safety
    ///
    /// `vec_index` must be a valid index.
    pub unsafe fn set_packed(&mut self, vec_index: usize, value: VeryPackedSecureField) {
        for i in 0..N_VERY_PACKED_ELEMS {
            let PackedQM31([PackedCM31([a, b]), PackedCM31([c, d])]) = value.0[i];
            self.columns[0].data.get_unchecked_mut(vec_index).0[i] = a;
            self.columns[1].data.get_unchecked_mut(vec_index).0[i] = b;
            self.columns[2].data.get_unchecked_mut(vec_index).0[i] = c;
            self.columns[3].data.get_unchecked_mut(vec_index).0[i] = d;
        }
    }

    pub fn to_vec(&self) -> Vec<SecureField> {
        izip!(
            self.columns[0].to_cpu(),
            self.columns[1].to_cpu(),
            self.columns[2].to_cpu(),
            self.columns[3].to_cpu(),
        )
        .map(|(a, b, c, d)| SecureField::from_m31_array([a, b, c, d]))
        .collect()
    }

    /// Transforms a `&mut SecureColumnByCoords<SimdBackend>` to a
    /// `&mut VeryPackedSecureColumnByCoords`.
    ///
    /// # Safety
    ///
    /// The resulting pointer does not update the underlying columns' `data`'s lengths.
    pub unsafe fn transform_under_mut(value: &mut SecureColumnByCoords<SimdBackend>) -> &mut Self {
        &mut *(std::ptr::addr_of!(*value) as *mut VeryPackedSecureColumnByCoords)
    }

    pub fn chunks_mut(
        &mut self,
        chunk_size: usize,
    ) -> impl ExactSizeIterator<Item = VeryPackedSecureColumnByCoordsMutSlice<'_>> {
        let [a, b, c, d] =
            self.columns.get_disjoint_mut([0, 1, 2, 3]).unwrap().map(|x| x.chunks_mut(chunk_size));
        izip!(a, b, c, d).map(|(a, b, c, d)| VeryPackedSecureColumnByCoordsMutSlice([a, b, c, d]))
    }

    #[cfg(feature = "parallel")]
    pub fn par_chunks_mut(
        &mut self,
        chunk_size: usize,
    ) -> impl IndexedParallelIterator<Item = VeryPackedSecureColumnByCoordsMutSlice<'_>> {
        let [a, b, c, d] = &mut self.columns;
        a.data
            .par_chunks_mut(chunk_size)
            .zip(b.data.par_chunks_mut(chunk_size))
            .zip(c.data.par_chunks_mut(chunk_size))
            .zip(d.data.par_chunks_mut(chunk_size))
            .map(|(((a, b), c), d)| {
                VeryPackedSecureColumnByCoordsMutSlice([
                    VeryPackedBaseColumnMutSlice(a),
                    VeryPackedBaseColumnMutSlice(b),
                    VeryPackedBaseColumnMutSlice(c),
                    VeryPackedBaseColumnMutSlice(d),
                ])
            })
    }
}

/// A global allocator that keeps large blocks in a cache every thread shares.
///
/// glibc serves each thread from its own arena. A large temporary that one rayon worker frees (an
/// interaction writer's denominators, a FRI layer, a quotient accumulator, a Merkle layer) stays in
/// that worker's arena, where the other workers cannot reuse it, so across 16 workers the freed
/// blocks pile up as holes: about 1.4 GB at the privacy proof's peak. Handing them back to the
/// kernel instead (a lower mmap threshold, one arena, `malloc_trim`) frees that memory but costs
/// 3.5% to 16% of the run in system calls and page faults.
///
/// Blocks of 1 MiB and up are mapped here instead, rounded up to a quarter of a power of two, which
/// is exact for the power-of-two sizes of most columns and layers. A freed block waits in its class
/// for the next request of that class, from any thread, which takes it without a system call. Idle
/// blocks stay within a budget on the whole live memory ([`LargeBlockCache::set_idle_budget`], none
/// by default): a freed block is kept only while the live blocks, large and small, and the idle
/// ones fit in it, and a request that finds its class empty first unmaps idle blocks of other
/// classes until the new block fits beside them, so that a new phase's blocks replace the idle
/// ones instead of adding to them. Near the proof's peak, where the live memory alone fills the
/// budget, no block waits idle. Smaller blocks, and blocks aligned past a page, go to the system
/// allocator as before. Proof bytes do not depend on where buffers come from.
#[cfg(unix)]
pub struct LargeBlockCache;

const LARGE_MIN_LOG: u32 = 20;
const LARGE_MAX_LOG: u32 = 40;
const LARGE_CLASSES: usize = ((LARGE_MAX_LOG - LARGE_MIN_LOG) * 4) as usize + 1;
/// Idle blocks a class can hold.
const LARGE_SLOTS: usize = 128;
const SPLIT_PIECES: usize = 16;
/// The most the live blocks and the idle ones take together while a block is kept idle.
static LARGE_IDLE_BUDGET: AtomicUsize = AtomicUsize::new(0);
/// The bytes of the live blocks of the cache's classes.
static LARGE_LIVE: AtomicUsize = AtomicUsize::new(0);
/// The bytes of the live smaller blocks, as the threads have flushed their balances.
static SMALL_LIVE: AtomicIsize = AtomicIsize::new(0);
/// A thread flushes its balance of smaller blocks once it moves this far, so that the count costs
/// no shared write per allocation.
const SMALL_FLUSH: usize = 1 << 20;

thread_local! {
    /// The thread's balance of smaller blocks not yet added to [`SMALL_LIVE`].
    static SMALL_PENDING: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// Counts `delta` bytes of smaller blocks allocated (or freed, if negative).
fn count_small(delta: isize) {
    let flush = SMALL_PENDING
        .try_with(|pending| {
            let balance = pending.get() + delta;
            if balance.unsigned_abs() < SMALL_FLUSH {
                pending.set(balance);
                0
            } else {
                pending.set(0);
                balance
            }
        })
        .unwrap_or(delta);
    if flush != 0 {
        SMALL_LIVE.fetch_add(flush, Ordering::Relaxed);
    }
}

/// The live memory: the cache's live blocks and the smaller ones (to within the threads' unflushed
/// balances).
fn live_bytes() -> usize {
    LARGE_LIVE.load(Ordering::Relaxed) + SMALL_LIVE.load(Ordering::Relaxed).max(0) as usize
}

#[cfg(unix)]
impl LargeBlockCache {
    /// Keeps freed blocks for reuse while the live memory and the idle blocks take at most
    /// `bytes` together (0, the default, unmaps every freed block).
    pub fn set_idle_budget(bytes: usize) {
        LARGE_IDLE_BUDGET.store(bytes, Ordering::Relaxed);
    }
}
pub fn release_idle_blocks_at_exit() {
    #[cfg(all(target_os = "linux", feature = "parallel"))]
    {
        const MADV_DONTNEED: core::ffi::c_int = 4;
        let mut blocks = vec![];
        while let Some(block) = LARGE_BLOCKS.evict() {
            blocks.push(block);
        }
        blocks.par_iter().for_each(|&(block, size)| advise_range(block, size, MADV_DONTNEED));
    }
}

/// Blocks of 2 MiB and up start on a 2 MiB boundary, so transparent huge pages can back all of
/// them.
const HUGE_PAGE: usize = 1 << 21;
const PROT_READ: core::ffi::c_int = 1;
const PROT_WRITE: core::ffi::c_int = 2;
const MAP_PRIVATE: core::ffi::c_int = 2;
#[cfg(target_os = "linux")]
const MAP_ANONYMOUS: core::ffi::c_int = 0x20;
#[cfg(not(target_os = "linux"))]
const MAP_ANONYMOUS: core::ffi::c_int = 0x1000;

/// Whole-huge-page blocks come from one reserved range (no mmap/madvise per block, freed ones
/// emptied by MADV_DONTNEED): no address-space write lock in the hot phases.
#[cfg(target_os = "linux")]
const REGION_BYTES: usize = 1 << 38;
#[cfg(target_os = "linux")]
static REGION_BASE: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "linux")]
static REGION_NEXT: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "linux")]
static REGION_STATE: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_os = "linux")]
fn region_base() -> Option<usize> {
    const MAP_NORESERVE: core::ffi::c_int = 0x4000;
    loop {
        match REGION_STATE.load(Ordering::Acquire) {
            2 => return Some(REGION_BASE.load(Ordering::Acquire)),
            3 => return None,
            0 if REGION_STATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() => {
                let mapped = unsafe {
                    mmap(
                        std::ptr::null_mut(),
                        REGION_BYTES + HUGE_PAGE,
                        PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE,
                        -1,
                        0,
                    )
                };
                if mapped as isize == -1 {
                    REGION_STATE.store(3, Ordering::Release);
                    return None;
                }
                let base = (mapped as usize + HUGE_PAGE - 1) & !(HUGE_PAGE - 1);
                advise_range(base, REGION_BYTES, 14);
                REGION_BASE.store(base, Ordering::Release);
                REGION_STATE.store(2, Ordering::Release);
                return Some(base);
            }
            _ => std::hint::spin_loop(),
        }
    }
}

#[cfg(target_os = "linux")]
fn region_alloc(size: usize) -> Option<usize> {
    if size % HUGE_PAGE != 0 {
        return None;
    }
    let base = region_base()?;
    let offset = REGION_NEXT.fetch_add(size, Ordering::Relaxed);
    (offset + size <= REGION_BYTES).then_some(base + offset)
}
#[cfg(not(target_os = "linux"))]
fn region_alloc(_size: usize) -> Option<usize> {
    None
}

unsafe fn release_block(block: usize, size: usize) {
    #[cfg(target_os = "linux")]
    {
        let base = REGION_BASE.load(Ordering::Acquire);
        if base != 0 && block >= base && block < base + REGION_BYTES {
            advise_range(block, size, 4);
            return;
        }
    }
    unsafe {
        munmap(block as *mut core::ffi::c_void, size);
    }
}

/// The idle blocks, as addresses in per-class slots, and their total size.
struct LargeBlocks {
    idle: AtomicUsize,
    counts: [AtomicUsize; LARGE_CLASSES],
    slots: [[AtomicUsize; LARGE_SLOTS]; LARGE_CLASSES],
}

static LARGE_BLOCKS: LargeBlocks = LargeBlocks {
    idle: AtomicUsize::new(0),
    counts: [const { AtomicUsize::new(0) }; LARGE_CLASSES],
    slots: [const { [const { AtomicUsize::new(0) }; LARGE_SLOTS] }; LARGE_CLASSES],
};

/// A conservative, allocation-free record of currently live private anonymous allocation bases.
/// Collisions lose optimization opportunities; they never replace a different live address.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct LiveAnonymousBlocks {
    slots: [AtomicUsize; 1 << 14],
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
static LIVE_ANONYMOUS_BLOCKS: LiveAnonymousBlocks = LiveAnonymousBlocks {
    slots: [const { AtomicUsize::new(0) }; 1 << 14],
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl LiveAnonymousBlocks {
    fn slot(&self, address: usize) -> &AtomicUsize {
        &self.slots[((address >> 21) ^ (address >> 35)) & (self.slots.len() - 1)]
    }

    fn register(&self, address: usize) {
        if address != 0 {
            let _ = self.slot(address).compare_exchange(
                0, address, Ordering::SeqCst, Ordering::SeqCst,
            );
        }
    }

    fn unregister(&self, address: usize) {
        if address != 0 {
            let _ = self.slot(address).compare_exchange(
                address, 0, Ordering::SeqCst, Ordering::SeqCst,
            );
        }
    }

    fn contains(&self, address: usize) -> bool {
        // Use a locked read-modify-write, not a potentially stale load. It observes the latest
        // slot modification, so an address removed before unmap cannot authorize a later,
        // unrelated allocation reusing that address. Exclusive Vec ownership prevents the
        // currently matching allocation from being deallocated before the caller's advice.
        address != 0 && self.slot(address).compare_exchange(
            address, address, Ordering::SeqCst, Ordering::SeqCst,
        ).is_ok()
    }
}

impl LargeBlocks {
    /// An idle block of the class, if there is one.
    fn take(&self, class: usize) -> Option<usize> {
        if self.counts[class].load(Ordering::Relaxed) == 0 {
            return None;
        }
        for slot in &self.slots[class] {
            if slot.load(Ordering::Relaxed) != 0 {
                let block = slot.swap(0, Ordering::Acquire);
                if block != 0 {
                    self.counts[class].fetch_sub(1, Ordering::Relaxed);
                    self.idle.fetch_sub(large_class_size(class), Ordering::Relaxed);
                    return Some(block);
                }
            }
        }
        None
    }

    /// Keeps a freed block of the class, unless it does not fit in the budget beside the live
    /// memory and the other idle blocks; the counters go up before the block is visible, so they
    /// never fall below what the slots hold.
    fn keep(&self, class: usize, block: usize) -> bool {
        self.keep_ex(class, block, true)
    }

    fn keep_ex(&self, class: usize, block: usize, budgeted: bool) -> bool {
        let size = large_class_size(class);
        if self.idle.fetch_add(size, Ordering::Relaxed) + size + live_bytes()
            > LARGE_IDLE_BUDGET.load(Ordering::Relaxed)
            && budgeted
        {
            self.idle.fetch_sub(size, Ordering::Relaxed);
            return false;
        }
        self.counts[class].fetch_add(1, Ordering::Relaxed);
        for slot in &self.slots[class] {
            if slot.compare_exchange(0, block, Ordering::Release, Ordering::Relaxed).is_ok() {
                return true;
            }
        }
        self.counts[class].fetch_sub(1, Ordering::Relaxed);
        self.idle.fetch_sub(size, Ordering::Relaxed);
        false
    }

    fn split(&self, class: usize) -> Option<usize> {
        let size = large_class_size(class);
        if self.idle.load(Ordering::Relaxed) < 2 * size {
            return None;
        }
        for big in (class + 1..LARGE_CLASSES).rev() {
            let big_size = large_class_size(big);
            if big_size < 2 * size || self.counts[big].load(Ordering::Relaxed) == 0 {
                continue;
            }
            let Some(block) = self.take(big) else {
                continue;
            };
            let pieces = (big_size / size).min(SPLIT_PIECES);
            for i in 1..pieces {
                let piece = block + i * size;
                if !self.keep_ex(class, piece, false) {
                    unsafe { release_block(piece, size) };
                }
            }
            let mut offset = block + pieces * size;
            let mut rest = big_size - pieces * size;
            while rest > 0 {
                let shift = (usize::BITS - rest.leading_zeros()).saturating_sub(3);
                let piece = (rest >> shift) << shift;
                let kept = match large_class(Layout::from_size_align(piece, 1).unwrap()) {
                    Some(piece_class) if large_class_size(piece_class) == piece => {
                        self.keep_ex(piece_class, offset, false)
                    }
                    _ => false,
                };
                if !kept {
                    unsafe { release_block(offset, piece) };
                }
                offset += piece;
                rest -= piece;
            }
            return Some(block);
        }
        None
    }

    /// An idle block of the largest class that has one, with its size.
    fn evict(&self) -> Option<(usize, usize)> {
        if self.idle.load(Ordering::Relaxed) == 0 {
            return None;
        }
        (0..LARGE_CLASSES).rev().find_map(|class| Some((self.take(class)?, large_class_size(class))))
    }
}

/// The class of a block the cache serves, or `None` for one the system allocator serves.
fn large_class(layout: Layout) -> Option<usize> {
    let size = layout.size();
    if size < 1 << LARGE_MIN_LOG || size > 1 << LARGE_MAX_LOG || layout.align() > 4096 {
        return None;
    }
    if size == 1 << LARGE_MIN_LOG {
        return Some(0);
    }
    // 2^k < size <= 2^(k + 1), rounded up to a quarter of 2^k.
    let k = usize::BITS - 1 - (size - 1).leading_zeros();
    Some(((k - LARGE_MIN_LOG) * 4) as usize + size.div_ceil(1 << (k - 2)) - 4)
}

fn large_class_size(class: usize) -> usize {
    if class == 0 {
        return 1 << LARGE_MIN_LOG;
    }
    ((class - 1) % 4 + 5) << (LARGE_MIN_LOG + ((class - 1) / 4) as u32 - 2)
}

#[cfg(unix)]
unsafe impl GlobalAlloc for LargeBlockCache {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = large_class(layout) else {
            count_small(layout.size() as isize);
            return System.alloc(layout);
        };
        let size = large_class_size(class);
        if let Some(block) = LARGE_BLOCKS.take(class) {
            LARGE_LIVE.fetch_add(size, Ordering::Relaxed);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            LIVE_ANONYMOUS_BLOCKS.register(block);
            return block as *mut u8;
        }
        if let Some(block) = LARGE_BLOCKS.split(class) {
            LARGE_LIVE.fetch_add(size, Ordering::Relaxed);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            LIVE_ANONYMOUS_BLOCKS.register(block);
            return block as *mut u8;
        }
        while live_bytes() + LARGE_BLOCKS.idle.load(Ordering::Relaxed) + size
            > LARGE_IDLE_BUDGET.load(Ordering::Relaxed)
            && let Some((block, block_size)) = LARGE_BLOCKS.evict()
        {
            release_block(block, block_size);
        }
        if let Some(block) = region_alloc(size) {
            LARGE_LIVE.fetch_add(size, Ordering::Relaxed);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            LIVE_ANONYMOUS_BLOCKS.register(block);
            return block as *mut u8;
        }
        let align = if size >= HUGE_PAGE { HUGE_PAGE } else { 1 };
        let block = if align == HUGE_PAGE {
            let mapped = mmap(
                std::ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            );
            if mapped as isize == -1 {
                return std::ptr::null_mut();
            }
            if mapped as usize % HUGE_PAGE == 0 {
                Some(mapped as usize)
            } else {
                munmap(mapped, size);
                None
            }
        } else {
            None
        };
        let block = match block {
            Some(block) => {
                LARGE_LIVE.fetch_add(size, Ordering::Relaxed);
                block
            }
            None => {
                let len = size + align - 1;
                let mapped = mmap(
                    std::ptr::null_mut(),
                    len,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    -1,
                    0,
                );
                if mapped as isize == -1 {
                    return std::ptr::null_mut();
                }
                LARGE_LIVE.fetch_add(size, Ordering::Relaxed);
                let start = mapped as usize;
                let block = (start + align - 1) & !(align - 1);
                if block > start {
                    munmap(mapped, block - start);
                }
                if start + len > block + size {
                    munmap((block + size) as *mut core::ffi::c_void, start + len - block - size);
                }
                block
            }
        };
        // In `madvise` THP mode the alignment alone buys nothing: ask for huge pages, so the
        // block takes one fault per 2 MiB instead of 512. A hint; the block is correct either way.
        #[cfg(target_os = "linux")]
        if align == HUGE_PAGE {
            madvise(block as *mut core::ffi::c_void, size, 14);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        LIVE_ANONYMOUS_BLOCKS.register(block);
        block as *mut u8
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let Some(class) = large_class(layout) else {
            count_small(-(layout.size() as isize));
            return System.dealloc(block, layout);
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        LIVE_ANONYMOUS_BLOCKS.unregister(block as usize);
        LARGE_LIVE.fetch_sub(large_class_size(class), Ordering::Relaxed);
        if !LARGE_BLOCKS.keep(class, block as usize) {
            release_block(block as usize, large_class_size(class));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::array;

    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    use super::BaseColumn;
    use crate::core::fields::cm31::CM31;
    use crate::core::fields::m31::BaseField;
    use crate::core::fields::qm31::SecureField;
    use crate::prover::backend::Column;
    use crate::prover::backend::simd::column::{CM31Column, SecureColumn, VeryPackedBaseColumn};
    use crate::prover::backend::simd::m31::N_LANES;
    use crate::prover::backend::simd::qm31::PackedQM31;
    use crate::prover::backend::simd::very_packed_m31::N_VERY_PACKED_ELEMS;
    use crate::prover::secure_column::SecureColumnByCoords;

    #[test]
    fn base_field_vec_from_iter_works() {
        let values: [BaseField; 30] = array::from_fn(BaseField::from);

        let res = values.into_iter().collect::<BaseColumn>();

        assert_eq!(res.to_cpu(), values);
    }

    #[test]
    fn secure_field_vec_from_iter_works() {
        let mut rng = SmallRng::seed_from_u64(0);
        let values: [SecureField; 30] = rng.random();

        let res = values.into_iter().collect::<SecureColumn>();

        assert_eq!(res.to_cpu(), values);
    }

    #[test]
    fn test_base_column_chunks_mut() {
        let values: [BaseField; N_LANES * 7] = array::from_fn(BaseField::from);
        let mut col = values.into_iter().collect::<BaseColumn>();

        const CHUNK_SIZE: usize = 2;
        let mut chunks = col.chunks_mut(CHUNK_SIZE);
        chunks[2].set(19, BaseField::from(1234));
        chunks[3].set(1, BaseField::from(5678));

        assert_eq!(col.at(2 * CHUNK_SIZE * N_LANES + 19), BaseField::from(1234));
        assert_eq!(col.at(3 * CHUNK_SIZE * N_LANES + 1), BaseField::from(5678));
    }

    #[test]
    fn test_secure_column_by_coords_chunks_mut() {
        const COL_PACKED_SIZE: usize = 16;
        let a: [BaseField; N_LANES * COL_PACKED_SIZE] = array::from_fn(BaseField::from);
        let b: [BaseField; N_LANES * COL_PACKED_SIZE] = array::from_fn(BaseField::from);
        let c: [BaseField; N_LANES * COL_PACKED_SIZE] = array::from_fn(BaseField::from);
        let d: [BaseField; N_LANES * COL_PACKED_SIZE] = array::from_fn(BaseField::from);
        let mut col = SecureColumnByCoords {
            columns: [a, b, c, d].map(|values| values.into_iter().collect::<BaseColumn>()),
        };

        let mut rng = SmallRng::seed_from_u64(0);
        let rand0 = PackedQM31::from_array(rng.random());
        let rand1 = PackedQM31::from_array(rng.random());

        const CHUNK_SIZE: usize = 4;
        let mut chunks: Vec<_> = col.chunks_mut(CHUNK_SIZE).collect();
        unsafe {
            chunks[2].set_packed(3, rand0);
            chunks[3].set_packed(1, rand1);

            assert_eq!(col.packed_at(2 * CHUNK_SIZE + 3).to_array(), rand0.to_array());
            assert_eq!(col.packed_at(3 * CHUNK_SIZE + 1).to_array(), rand1.to_array());
        }
    }
    #[test]
    pub fn test_split_at_mid_base_column() {
        const PACKED_LENGTH: usize = 8;
        let values: [BaseField; N_LANES * PACKED_LENGTH] = array::from_fn(BaseField::from);
        let col: BaseColumn = values.into_iter().collect();
        let (lhs, rhs) = col.split_at_mid();

        assert_eq!(lhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(rhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(lhs.to_cpu(), values[..values.len() / 2]);
        assert_eq!(rhs.to_cpu(), values[values.len() / 2..]);
    }

    #[test]
    fn test_split_at_mid_secure_column() {
        const PACKED_LENGTH: usize = 8;
        let values: [SecureField; N_LANES * PACKED_LENGTH] = array::from_fn(SecureField::from);
        let col: SecureColumn = values.into_iter().collect();
        let (lhs, rhs) = col.split_at_mid();
        assert_eq!(lhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(rhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(lhs.to_cpu(), values[..values.len() / 2]);
        assert_eq!(rhs.to_cpu(), values[values.len() / 2..]);
    }

    #[test]
    fn test_split_at_mid_cm31_column() {
        const PACKED_LENGTH: usize = 8;
        let values: [CM31; N_LANES * PACKED_LENGTH] =
            array::from_fn(|i| CM31::from_u32_unchecked(i as u32, i as u32));
        let col: CM31Column = values.into_iter().collect();
        let (lhs, rhs) = col.split_at_mid();
        assert_eq!(lhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(rhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(lhs.to_cpu(), values[..values.len() / 2]);
        assert_eq!(rhs.to_cpu(), values[values.len() / 2..]);
    }
    #[test]
    fn test_split_at_mid_very_packed_base_column() {
        const PACKED_LENGTH: usize = 8;
        let values: [BaseField; N_LANES * N_VERY_PACKED_ELEMS * PACKED_LENGTH] =
            array::from_fn(BaseField::from);
        let col: VeryPackedBaseColumn = values.into_iter().collect();
        let (lhs, rhs) = col.split_at_mid();
        assert_eq!(lhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(rhs.data.len(), PACKED_LENGTH / 2);
        assert_eq!(lhs.to_cpu(), values[..values.len() / 2]);
        assert_eq!(rhs.to_cpu(), values[values.len() / 2..]);
    }
}
