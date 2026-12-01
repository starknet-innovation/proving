#![allow(unused_parens)]
#![allow(dead_code)]
use std::simd::u32x16;

use crate::circuit_air::components::verify_bitwise_xor_12::{
    Claim, EXPAND_BITS, InteractionClaim, LIMB_BITS, LOG_SIZE, N_MULT_COLUMNS,
};
use crate::witness::components::prelude::*;

pub type InputType = [M31; 3];
pub type PackedInputType = [PackedM31; 3];

pub struct ClaimGenerator {
    pub mults: [AtomicMultiplicityColumn; N_MULT_COLUMNS],
}
impl ClaimGenerator {
    #[allow(clippy::new_without_default)]
    pub fn new(_preprocessed_trace: Arc<PreProcessedTrace>) -> Self {
        Self { mults: std::array::from_fn(|_| AtomicMultiplicityColumn::new(1 << LOG_SIZE)) }
    }

    pub fn write_trace(
        self,
    ) -> (Vec<CircleEvaluation<SimdBackend, M31, BitReversedOrder>>, Claim, InteractionClaimGenerator)
    {
        let mults = self.mults.map(AtomicMultiplicityColumn::into_simd_vec);

        let domain = CanonicCoset::new(LOG_SIZE).circle_domain();
        // The columns are copied on the workers (the multiplicities stay for the interaction).
        let trace = mults
            .par_iter()
            .map(|mults| CircleEvaluation::new(domain, BaseColumn::from_simd(mults.clone())))
            .collect::<Vec<_>>();
        let lookup_data = LookupData { mults };

        (trace, Claim {}, InteractionClaimGenerator { lookup_data })
    }

    pub fn add_input(&self, [M31(a), M31(b), ..]: &InputType) {
        let [[al, ah], [bl, bh]] = [*a, *b].map(|x| [x & ((1 << LIMB_BITS) - 1), x >> LIMB_BITS]);
        let column_index = (ah << EXPAND_BITS) + bh;
        let row_index = (al << LIMB_BITS) + bl;
        self.mults[column_index as usize].increase_at(row_index);
    }

    pub fn add_packed_inputs(&self, packed_inputs: &[PackedInputType], _relation_index: usize) {
        packed_inputs.into_par_iter().for_each(|packed_input| self.add_packed_input(packed_input));
    }

    /// [`Self::add_packed_inputs`] of the tuples of several columns that `widen` turns into packed
    /// inputs, each widened in turn instead of into a copy of its column, in one pass over the
    /// columns' rows (omarespejel, rgr1_3f4875e7).
    pub fn add_widened_inputs<T: Sync, const K: usize>(
        &self,
        columns: [&[T]; K],
        widen: impl Fn(&T) -> PackedInputType + Sync,
    ) {
        let n_rows = columns[0].len();
        assert!(columns.iter().all(|column| column.len() == n_rows));
        (0..n_rows).into_par_iter().for_each(|row| {
            for column in &columns {
                self.add_packed_input(&widen(&column[row]));
            }
        });
    }

    #[inline]
    fn add_packed_input(&self, packed_input: &PackedInputType) {
        let [a, b] = [packed_input[0].into_simd(), packed_input[1].into_simd()];
        let mask = std::simd::Simd::splat((1 << LIMB_BITS) - 1);
        let column_index = ((a >> LIMB_BITS) << EXPAND_BITS) + (b >> LIMB_BITS);
        let row_index = ((a & mask) << LIMB_BITS) + (b & mask);
        for (column, row) in column_index.to_array().into_iter().zip(row_index.to_array()) {
            self.mults[column as usize].increase_at(row);
        }
    }
}

#[derive(Uninitialized, IterMut, ParIterMut)]
struct LookupData {
    mults: [Vec<PackedM31>; N_MULT_COLUMNS],
}

pub struct InteractionClaimGenerator {
    lookup_data: LookupData,
}
impl InteractionClaimGenerator {
    pub fn write_interaction_trace(
        self,
        common_lookup_elements: &relations::CommonLookupElements,
    ) -> (Vec<CircleEvaluation<SimdBackend, M31, BitReversedOrder>>, InteractionClaim) {
        let relation_id = PackedM31::broadcast(M31::from(648362599));
        let mut logup_gen = unsafe { LogupTraceGenerator::uninitialized(LOG_SIZE) };

        // [0, 1, 2, ..., N_LANES - 1].
        let zero_to_n_lanes = u32x16::from_array(std::array::from_fn(|i| i as u32));

        const EXPAND_BITS_MASK: u32 = (1 << EXPAND_BITS) - 1;

        // Batch two lookups at a time: logup column `k` sums the lookups of the multiplicity
        // columns `i0 = 2k` and `i1 = 2k + 1`. The columns are written in one pass over the rows.
        let mults = &self.lookup_data.mults;
        logup_gen.write_frac_cols(N_MULT_COLUMNS / 2, |col, vec_row| {
            let (i0, i1) = (2 * col, 2 * col + 1);
            if mults[i0][vec_row].is_zero() && mults[i1][vec_row].is_zero() {
                return (PackedQM31::zero(), PackedQM31::zero());
            }
            // Each multiplicity column represents a different combination of `EXPAND_BITS`
            // MSBs of each enumeration column. For example, if `EXPAND_BITS == 1`, then the
            // multiplicity columns are: 0b00, 0b01, 0b10, 0b11.
            // Extract ah, bh from column index, to be used as the high part of a and b.
            let ah0 = i0 as u32 >> EXPAND_BITS;
            let bh0 = i0 as u32 & EXPAND_BITS_MASK;

            // Repeat for the second lookup.
            let ah1 = i1 as u32 >> EXPAND_BITS;
            let bh1 = i1 as u32 & EXPAND_BITS_MASK;

            // vec_row is LIMB_BITS of al and LIMB_BITS - LOG_N_LANES of bl. The low part of
            // bl is just the consecutive numbers 0 .. N_LANES-1.
            let al = vec_row as u32 >> (LIMB_BITS - LOG_N_LANES);
            let blh = vec_row as u32 & ((1 << (LIMB_BITS - LOG_N_LANES)) - 1);

            // Construct the 3 vectors a, b, c.
            let a0 = u32x16::splat((ah0 << LIMB_BITS) | al);
            let a1 = u32x16::splat((ah1 << LIMB_BITS) | al);
            let b0 = u32x16::splat((bh0 << LIMB_BITS) | (blh << LOG_N_LANES)) | zero_to_n_lanes;
            let b1 = u32x16::splat((bh1 << LIMB_BITS) | (blh << LOG_N_LANES)) | zero_to_n_lanes;

            let c0 = a0 ^ b0;
            let c1 = a1 ^ b1;

            let (v0, v1) = unsafe {
                (
                    [a0, b0, c0].map(|v| PackedM31::from_simd_unchecked(v)),
                    [a1, b1, c1].map(|v| PackedM31::from_simd_unchecked(v)),
                )
            };

            let p0: PackedQM31 =
                common_lookup_elements.combine(&[relation_id, v0[0], v0[1], v0[2]]);
            let p1: PackedQM31 =
                common_lookup_elements.combine(&[relation_id, v1[0], v1[1], v1[2]]);
            (p0 * (-mults[i1][vec_row]) + p1 * (-mults[i0][vec_row]), p1 * p0)
        });

        let (trace, claimed_sum) = logup_gen.finalize_last();

        (trace, InteractionClaim { claimed_sum })
    }
}
