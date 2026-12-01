use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use hashbrown::{HashMap, HashSet};
use indexmap::IndexMap;
use itertools::zip_eq;
use num_traits::{One, Zero};
use stwo::core::fields::m31::M31;
use stwo::core::fields::qm31::QM31;

use crate::blake::m31_to_u32_into;
use crate::circuit::{Add, Circuit, ShiftVars};
use crate::finalize_constants::finalize_constants;
use crate::ivalue::IValue;
use crate::ops::{add_into, output, pointwise_mul_into};
use crate::stats::Stats;

#[cfg(test)]
#[path = "context_test.rs"]
pub mod test;

/// The address of the `u` variable.
pub const U_VAR_IDX: usize = 2;
/// The value of `u`.
pub const U_VALUE: QM31 = QM31::from_m31(M31(0), M31(0), M31(1), M31(0));

/// Represents a variable in a [Circuit].
///
/// A [Var] represents a `QM31` value.
/// In some cases, it may be restricted to an `M31` or a boolean value by adding constraints to the
/// circuit. For example, `x = x * x` will enforce that `x` is either `0` or `1`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Var {
    pub idx: usize,
}
impl std::fmt::Debug for Var {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}]", self.idx)
    }
}

/// Represents a variable that is guessed.
#[derive(PartialEq, Eq)]
pub enum GuessVar {
    // The guessed value is in the base field `M31`.
    M31(Var),
    // The guessed value is in the field `QM31`.
    QM31(Var),
    // The guessed value is a 16-bit unsigned integer.
    U16(Var),
}

/// The map from a constant's value to its variable. Insertion order is what `finalize_constants`
/// iterates, and it does not depend on the hasher; the hasher only serves the lookups, one per
/// use of a constant while the circuit is built.
pub type ConstantsMap = IndexMap<QM31, Var, BuildHasherDefault<ConstantHasher>>;

/// A multiply-and-rotate hasher for the constants map: a `QM31` key hashes as its four `M31`
/// words, which is a few cycles here against the default SipHash's tens.
#[derive(Clone, Copy, Default)]
pub struct ConstantHasher(u64);

impl ConstantHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for ConstantHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.mix(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u32(&mut self, word: u32) {
        self.mix(u64::from(word));
    }

    #[inline]
    fn write_u64(&mut self, word: u64) {
        self.mix(word);
    }

    #[inline]
    fn write_usize(&mut self, word: usize) {
        self.mix(word as u64);
    }
}

/// Represents the information required to build a [Circuit].
///
/// Context can be used in two ways:
/// 1. To build just the [Circuit] with no concrete values for the variables.
/// 2. To build the [Circuit] with concrete `QM31` values for the variables.
///
/// In the first case the type `Value` is set to `NoValue`, and in the second case it is set to
/// `QM31`.
pub struct Context<Value: IValue> {
    pub circuit: Circuit,
    constants: ConstantsMap,
    values: Vec<Value>,
    /// Counters tracking how many of each gate/operation were emitted while building the circuit.
    ///
    /// NOTE: These stats are independent of the arithmetization of the circuit — they count
    /// circuit-level operations, not AIR component rows, and do NOT account for all the extra
    /// gates that finalization appends (e.g. the padding gates added by `finalize_context`).
    /// Do not rely on them to size AIR components.
    // TODO(Ilya): Consider removing `stats` entirely.
    pub stats: Stats,
    /// Set of variables that were marked by the code as "unused".
    /// [Self::check_vars_used] checks that these are indeed unused.
    unused_vars: HashSet<usize>,
    /// Set of variables that were marked by the code as "maybe unused". These skip
    /// the checks in [Self::check_vars_used] entirely.
    maybe_unused_vars: HashSet<usize>,
    /// Set of variables that are not the result of a gate, but instead are provided by the prover.
    ///
    /// `None` if the set of guessed variables has already been finalized.
    ///
    /// See [crate::ops::guess].
    pub guessed_vars: Option<Vec<GuessVar>>,
    /// Variables allocated by [Self::reserve] whose values have not been supplied yet. Assignment
    /// happens through method [Self::set_outputs]. Reading a reserved variable via
    /// [Self::get] triggers a debug assertion.
    reserved_vars: Vec<usize>,
    /// One past the largest index in `reserved_vars`, or 0 when it is empty: a read of a variable
    /// at or past it cannot be a read of a reserved variable, so [Self::get] skips the scan of
    /// `reserved_vars` for it (every variable the circuit creates after its reserved wires).
    reserved_bound: usize,
    /// Debug only. If true, equality is asserted when adding the `eq` gate; if false, no
    /// assertion is made during construction and equality can be checked later at validation.
    pub assert_eq_on_eval: bool,
    /// Debug only. A map from variable name to the corresponding [Var].
    pub debug_info: HashMap<String, Var>,
    /// Set by [FinalizedContext::release_on_padding]: padding then hands the values to the proof
    /// and frees the gates.
    release_on_padding: bool,
    /// For a piece of [Self::build_in_parallel]: the values of the context it was split from.
    /// The piece's own variables follow them, and `values` holds only those.
    base: Option<Arc<Vec<Value>>>,
}

impl<Value: IValue> Context<Value> {
    /// Creates a new context with `n_reserved` wires at addresses `3 + i`, for `i ∈ [0,
    /// n_reserved)`.
    pub fn new(n_reserved: usize) -> Self {
        let mut context = Context::default();
        for _ in 0..n_reserved {
            context.reserve();
        }
        context
    }

    pub fn values(&self) -> &Vec<Value> {
        &self.values
    }

    pub fn constants(&self) -> &ConstantsMap {
        &self.constants
    }

    pub fn zero(&self) -> Var {
        Var { idx: 0 }
    }

    pub fn one(&self) -> Var {
        Var { idx: 1 }
    }

    pub fn u(&self) -> Var {
        Var { idx: U_VAR_IDX }
    }

    /// Creates a new variable.
    #[inline]
    pub fn new_var(&mut self, value: Value) -> Var {
        let idx = self.circuit.n_vars;
        self.circuit.n_vars += 1;
        self.values.push(value);
        Var { idx }
    }

    /// Whether this context hands its values over and drops its gates once it is padded (see
    /// [FinalizedContext::release_on_padding]).
    pub fn releases_on_padding(&self) -> bool {
        self.release_on_padding
    }

    /// Appends `count` copies of `pattern` as new variables, numbered after the existing ones, with
    /// no gates. Only for a context released at padding, whose gates are dropped right after it
    /// is padded: the values and the variable numbering are exactly those that `count` more
    /// padding gates producing `pattern` each would have left.
    pub fn append_released_padding_values(&mut self, pattern: &[Value], count: usize) {
        use rayon::prelude::*;
        assert!(self.release_on_padding, "only a context released at padding drops its gates");
        let len = pattern.len();
        if len == 0 {
            return;
        }
        // Written on rayon's workers, each value into its place (the padding is millions of
        // values, appended on one core before).
        self.values.par_extend(
            (0..len * count).into_par_iter().with_min_len(1 << 16).map(|i| pattern[i % len]),
        );
        self.circuit.n_vars += len * count;
    }

    /// Reserves room for `n` more variables' values.
    pub fn reserve_vars(&mut self, n: usize) {
        self.values.reserve(n);
    }

    pub fn reserved_ranges(&mut self) -> Vec<(usize, usize)> {
        fn range<T>(v: &mut Vec<T>) -> (usize, usize) {
            let spare = v.spare_capacity_mut();
            (spare.as_ptr() as usize, std::mem::size_of_val(spare))
        }
        let c = &mut self.circuit;
        vec![
            range(&mut self.values),
            range(&mut c.add),
            range(&mut c.sub),
            range(&mut c.mul),
            range(&mut c.pointwise_mul),
            range(&mut c.eq),
            range(&mut c.triple_xor),
            range(&mut c.m31_to_u32),
            range(&mut c.blake_g_gate),
            range(&mut c.permutation),
            range(&mut c.output),
        ]
    }

    /// Reserves room for `counts` more gates of each kind, in the order add, sub, mul,
    /// pointwise_mul, eq, triple_xor, m31_to_u32, blake_g_gate, permutation, output: a gate vector
    /// filled to that size is then written once instead of being copied at every growth.
    pub fn reserve_gates(&mut self, counts: &[usize; 10]) {
        let [add, sub, mul, pointwise_mul, eq, triple_xor, m31_to_u32, blake_g_gate, permutation, output] =
            *counts;
        self.circuit.add.reserve(add);
        self.circuit.sub.reserve(sub);
        self.circuit.mul.reserve(mul);
        self.circuit.pointwise_mul.reserve(pointwise_mul);
        self.circuit.eq.reserve(eq);
        self.circuit.triple_xor.reserve(triple_xor);
        self.circuit.m31_to_u32.reserve(m31_to_u32);
        self.circuit.blake_g_gate.reserve(blake_g_gate);
        self.circuit.permutation.reserve(permutation);
        self.circuit.output.reserve(output);
    }

    /// Returns the value of a variable.
    #[inline(always)]
    pub fn get(&self, var: Var) -> Value {
        if var.idx < self.reserved_bound {
            self.check_not_reserved(var);
        }
        match &self.base {
            None => self.values[var.idx],
            Some(base) if var.idx < base.len() => base[var.idx],
            Some(base) => self.values[var.idx - base.len()],
        }
    }

    /// The scan of `reserved_vars` behind [Self::get]'s bound check, kept out of its inlined body.
    #[cold]
    #[inline(never)]
    fn check_not_reserved(&self, var: Var) {
        assert!(!self.reserved_vars.contains(&var.idx), "read of reserved variable",);
    }

    /// Builds `n` independent pieces of the circuit on rayon's workers and appends them in order:
    /// the result is the context that calling `build(context, 0)`, ..., `build(context, n - 1)` one
    /// after the other would give, variable for variable and gate for gate.
    ///
    /// Each piece starts from this context as it is now (its variables, values, constants and
    /// reserved variables), adds its own variables after them, and is then renumbered to follow
    /// the pieces before it. So the calls must not depend on each other, and none may create a
    /// constant: a constant is created on first use, and a later call would reuse it. A call that
    /// does is detected, and then nothing is appended and `false` is returned, for the caller to
    /// build the pieces one after the other instead.
    pub fn build_in_parallel(
        &mut self,
        n: usize,
        build: impl Fn(&mut Context<Value>, usize) + Sync,
    ) -> bool {
        self.build_in_parallel_with_outputs(n, |context, i| {
            build(context, i);
            vec![]
        })
        .is_some()
    }

    /// [Self::build_in_parallel], where each call also returns variables (its own or the
    /// context's): they are returned per call, renumbered as its piece is, so they are the
    /// variables the calls one after the other would have returned. `None` where
    /// [Self::build_in_parallel] returns `false` (nothing appended).
    pub fn build_in_parallel_with_outputs(
        &mut self,
        n: usize,
        build: impl Fn(&mut Context<Value>, usize) -> Vec<Var> + Sync,
    ) -> Option<Vec<Vec<Var>>> {
        self.build_pieces(n, None, build)
    }

    pub fn size_mark(&self) -> (usize, [usize; 10]) {
        let c = &self.circuit;
        (
            c.n_vars,
            [
                c.add.len(),
                c.sub.len(),
                c.mul.len(),
                c.pointwise_mul.len(),
                c.eq.len(),
                c.triple_xor.len(),
                c.m31_to_u32.len(),
                c.blake_g_gate.len(),
                c.permutation.len(),
                c.output.len(),
            ],
        )
    }

    pub fn build_in_parallel_sized(
        &mut self,
        n: usize,
        mark: (usize, [usize; 10]),
        build: impl Fn(&mut Context<Value>, usize) + Sync,
    ) -> bool {
        let size = self.size_since(mark);
        self.build_pieces(n, Some(size), |context, i| {
            build(context, i);
            vec![]
        })
        .is_some()
    }

    pub fn size_since(&self, mark: (usize, [usize; 10])) -> (usize, [usize; 10]) {
        let (vars, gates) = self.size_mark();
        (vars - mark.0, std::array::from_fn(|k| gates[k] - mark.1[k]))
    }

    fn build_pieces(
        &mut self,
        n: usize,
        size: Option<(usize, [usize; 10])>,
        build: impl Fn(&mut Context<Value>, usize) -> Vec<Var> + Sync,
    ) -> Option<Vec<Vec<Var>>> {
        use rayon::prelude::*;
        let n_base = self.circuit.n_vars;
        let base = Arc::new(std::mem::take(&mut self.values));
        let this = &*self;
        let (pieces, outputs): (Vec<Context<Value>>, Vec<Vec<Var>>) = (0..n)
            .into_par_iter()
            .map(|i| {
                let mut piece = Context {
                    circuit: Circuit { n_vars: n_base, ..Circuit::default() },
                    constants: this.constants.clone(),
                    values: vec![],
                    stats: Stats::default(),
                    unused_vars: HashSet::new(),
                    maybe_unused_vars: HashSet::new(),
                    guessed_vars: this.guessed_vars.as_ref().map(|_| vec![]),
                    reserved_vars: this.reserved_vars.clone(),
                    reserved_bound: this.reserved_bound,
                    assert_eq_on_eval: this.assert_eq_on_eval,
                    debug_info: HashMap::new(),
                    release_on_padding: false,
                    base: Some(base.clone()),
                };
                if let Some((vars, gates)) = &size {
                    piece.values.reserve(*vars);
                    piece.reserve_gates(gates);
                }
                let outputs = build(&mut piece, i);
                piece.base = None;
                (piece, outputs)
            })
            .unzip();
        self.values = Arc::try_unwrap(base).unwrap_or_else(|_| unreachable!("every piece dropped its base"));
        if pieces.iter().any(|piece| piece.constants.len() != self.constants.len()) {
            return None;
        }
        // Renumber each piece's variables to follow the pieces before it, and append the pieces in
        // order. The values and gates are copied on rayon's workers, each into its place: a
        // sequential append of the hundreds of MB the pieces hold took longer than building them.
        let mut offsets = Vec::with_capacity(n);
        let mut n_vars = n_base;
        for piece in &pieces {
            offsets.push(n_vars - n_base);
            n_vars += piece.circuit.n_vars - n_base;
        }
        let shift_by = |offset: usize| move |idx: usize| if idx >= n_base { idx + offset } else { idx };
        par_append(&mut self.values, pieces.iter().map(|piece| &piece.values).collect(), |value, _| *value);
        macro_rules! append_gates {
            ($($field:ident),*) => {$(
                let parts = pieces.iter().map(|piece| &piece.circuit.$field).collect();
                par_append(&mut self.circuit.$field, parts, |gate, k| {
                    let mut gate = gate.clone();
                    gate.shift_vars(&shift_by(offsets[k]));
                    gate
                });
            )*};
        }
        append_gates!(add, sub, mul, pointwise_mul, eq, triple_xor, m31_to_u32, blake_g_gate, permutation, output);
        for (piece, &offset) in pieces.into_iter().zip(&offsets) {
            let shift = shift_by(offset);
            self.stats.add_assign(&piece.stats);
            self.unused_vars.extend(piece.unused_vars.iter().map(|&idx| shift(idx)));
            self.maybe_unused_vars.extend(piece.maybe_unused_vars.iter().map(|&idx| shift(idx)));
            if let (Some(guessed), Some(piece_guessed)) = (self.guessed_vars.as_mut(), piece.guessed_vars) {
                guessed.extend(piece_guessed.into_iter().map(|mut guessed| {
                    let (GuessVar::M31(var) | GuessVar::QM31(var) | GuessVar::U16(var)) = &mut guessed;
                    var.idx = shift(var.idx);
                    guessed
                }));
            }
            self.debug_info.extend(piece.debug_info.into_iter().map(|(name, var)| (name, Var { idx: shift(var.idx) })));
        }
        assert_eq!(self.circuit.n_vars, n_base);
        self.circuit.n_vars = n_vars;
        assert_eq!(self.values.len(), n_vars);
        Some(
            outputs
                .into_iter()
                .zip(&offsets)
                .map(|(vars, &offset)| {
                    vars.into_iter().map(|var| Var { idx: shift_by(offset)(var.idx) }).collect()
                })
                .collect(),
        )
    }

    /// Allocates a fresh variable with no concrete value yet.
    ///
    /// Reading the value before assignment triggers a debug assertion in [`Self::get`].
    pub fn reserve(&mut self) -> Var {
        let reserved = self.new_var(Value::placeholder());
        self.reserved_vars.push(reserved.idx);
        self.reserved_bound = self.reserved_bound.max(reserved.idx + 1);
        reserved
    }

    /// Given a vector of variables, it copies their values into the reserved variables and marks
    /// the reserved variables as outputs. It also adds an `Add` gate to yield and constrain the
    /// reserved vars.
    ///
    /// Panics if `vars` has a different length than the number of the currently reserved variables.
    pub fn set_outputs(&mut self, vars: &[Var]) {
        self.reserved_bound = 0;
        for (reserved, var) in zip_eq(std::mem::take(&mut self.reserved_vars), vars) {
            let value = self.get(*var);
            self.values[reserved] = value;
            self.circuit.add.push(Add { in0: var.idx, in1: self.zero().idx, out: reserved });
            output(self, Var { idx: reserved });
        }
    }

    pub fn constant(&mut self, value: QM31) -> Var {
        if let Some(var) = self.constants.get(&value) {
            *var
        } else {
            let var = self.new_var(Value::from_qm31(value));
            self.constants.insert(value, var);
            var
        }
    }

    /// Marks a variable as unused.
    ///
    /// See [Self::check_vars_used].
    pub fn mark_as_unused(&mut self, var: Var) {
        assert!(self.unused_vars.insert(var.idx));
    }

    /// Marks a variable as "maybe unused".
    ///
    /// See [Self::check_vars_used].
    pub fn mark_as_maybe_unused(&mut self, var: &Var) {
        assert!(self.maybe_unused_vars.insert(var.idx));
    }

    /// Checks that all the variables that were defined are used in the circuit by some gate.
    ///
    /// This is a sanity check for the correction of the circuit.
    ///
    /// Variables that were marked as unused by the code are excluded.
    pub fn check_vars_used(&self) {
        let var_uses = self.circuit.compute_multiplicities().0;
        for (idx, uses) in var_uses.iter().enumerate() {
            let unused = *uses == 0;
            let marked_as_unused = self.unused_vars.contains(&idx);
            if !unused && marked_as_unused {
                panic!("Variable {idx} is used but marked as unused");
            }
            if unused && !(marked_as_unused || self.maybe_unused_vars.contains(&idx)) {
                panic!("Variable {idx} is unused but not marked as unused");
            }
        }
    }

    /// Finalizes the set of guessed variables by adding a trivial constraint for each guessed
    /// variable.
    ///
    /// Each gate in the circuit has lookups for its inputs (use lookups) and outputs (yield
    /// lookups).
    /// For the lookup constraints to hold and be sound, we need to make sure that each variable
    /// appears exactly once as a yield lookup.
    /// For guessed value, add a trivial constraint so that the new variable appears once as
    /// a yield.
    ///
    /// This is `pub(crate)` and only called internally by [`Self::finalize`]. Tests that need to
    /// run this step in isolation go through [`crate::test_utils::finalize_guessed_vars`].
    pub(crate) fn finalize_guessed_vars(&mut self) {
        for guessed_var in self.guessed_vars.take().unwrap() {
            match guessed_var {
                // An M31 guess must be constrained to the base field. Pointwise-multiplying by
                // `one = (1, 0, 0, 0)` forces the upper three M31 limbs to zero, and yields `var`.
                GuessVar::M31(var) => {
                    pointwise_mul_into(self, var, self.one(), var);
                }
                // A QM31 guess is unrestricted; the trivial `var + 0 = var` gate only yields `var`.
                GuessVar::QM31(var) => {
                    add_into(self, var, self.zero(), var);
                }
                GuessVar::U16(var) => {
                    // A U16 guess must be constrained to a 16-bit unsigned integer.
                    // Asserting `(x, 0, 0, 0) == (x & 0xFFFF, x >> 16, 0, 0)` forces `x >> 16`
                    // to be zero, i.e. `x` to be a 16-bit unsigned integer.
                    m31_to_u32_into(self, var, var);
                }
            }
        }
    }

    pub fn finalize(mut self, check_vars_used: bool) -> FinalizedContext<Value> {
        assert!(
            self.reserved_vars.is_empty(),
            "Some reserved variables were never assigned (idxs: {:?})",
            self.reserved_vars,
        );
        finalize_constants(&mut self);
        if check_vars_used {
            self.check_vars_used();
        }
        self.finalize_guessed_vars();
        FinalizedContext { context: self }
    }
}

impl<Value: IValue> Default for Context<Value> {
    fn default() -> Self {
        let mut res = Self {
            circuit: Circuit::default(),
            constants: ConstantsMap::default(),
            values: vec![],
            stats: Stats::default(),
            unused_vars: HashSet::new(),
            maybe_unused_vars: HashSet::new(),
            guessed_vars: Some(vec![]),
            reserved_vars: vec![],
            reserved_bound: 0,
            assert_eq_on_eval: false,
            debug_info: HashMap::new(),
            release_on_padding: false,
            base: None,
        };
        // Register zero, one, and u as the first constants.
        res.constant(QM31::zero());
        res.constant(QM31::one());
        let u_var = res.constant(U_VALUE); // u at idx 2
        assert_eq!(u_var.idx, U_VAR_IDX);
        // Add `u` to the outputs.
        output(&mut res, u_var);
        res
    }
}

/// A context with real QM31 values.
pub type TraceContext = Context<QM31>;

impl TraceContext {
    /// Returns `true` if the values satisfy the circuit.
    pub fn is_circuit_valid(&self) -> bool {
        self.circuit.check(self.values()).is_ok()
    }

    /// Validates that the values satisfy the circuit.
    pub fn validate_circuit(&self) {
        self.circuit.check(self.values()).unwrap();
    }

    pub fn enable_assert_eq_on_eval(&mut self) {
        self.assert_eq_on_eval = true;
    }
}

pub struct FinalizedContext<Value: IValue> {
    pub context: Context<Value>,
}

impl<Value: IValue> FinalizedContext<Value> {
    pub fn circuit(&self) -> &Circuit {
        &self.context.circuit
    }

    pub fn stats(&self) -> &Stats {
        &self.context.stats
    }

    pub fn values(&self) -> &Vec<Value> {
        self.context.values()
    }

    pub fn check_vars_used(&self) {
        self.context.check_vars_used();
    }

    pub fn get(&self, var: Var) -> Value {
        self.context.get(var)
    }

    /// Marks this context as one whose padding is its last change before it is proved: padding
    /// then hands the values over to the proof, which reads them only to write its base trace and
    /// frees them right after, and frees the gates, which nothing reads once the circuit is padded
    /// (the proof reads the preprocessed circuit). Afterwards [Self::values] is empty and
    /// [Self::circuit] keeps only `n_vars`.
    pub fn release_on_padding(&mut self) {
        self.context.release_on_padding = true;
    }

    /// Clears [Self::release_on_padding], for a caller that reads the circuit after padding it.
    pub fn keep_on_padding(&mut self) {
        self.context.release_on_padding = false;
    }

    /// Called once the context is padded: releases it if [Self::release_on_padding] was set.
    pub fn release_if_requested(&mut self) {
        let context = &mut self.context;
        if !std::mem::take(&mut context.release_on_padding) {
            return;
        }
        Value::release_values(std::mem::take(&mut context.values));
        context.circuit = Circuit { n_vars: context.circuit.n_vars, ..Circuit::default() };
        context.constants = ConstantsMap::default();
        context.unused_vars = HashSet::new();
        context.maybe_unused_vars = HashSet::new();
        context.debug_info = HashMap::new();
    }
}

impl FinalizedContext<QM31> {
    pub fn is_circuit_valid(&self) -> bool {
        self.context.is_circuit_valid()
    }

    pub fn validate_circuit(&self) {
        self.context.validate_circuit();
    }
}

/// Appends `parts` to `dst` in order, mapping each element with `f(element, part index)`, on
/// rayon's workers (each element is written once, into its place).
fn par_append<T: Send + Sync, U: Send>(
    dst: &mut Vec<U>,
    parts: Vec<&Vec<T>>,
    f: impl Fn(&T, usize) -> U + Sync,
) {
    use rayon::prelude::*;
    let mut starts = Vec::with_capacity(parts.len());
    let mut total = 0;
    for part in &parts {
        starts.push(total);
        total += part.len();
    }
    // Pieces of one length (the queries' checks) locate their part by division; otherwise by a
    // binary search of the starts.
    let uniform = parts.first().map(|part| part.len()).filter(|&len| len > 0 && parts.iter().all(|part| part.len() == len));
    dst.par_extend((0..total).into_par_iter().map(|i| {
        let k = match uniform {
            Some(len) => i / len,
            None => starts.partition_point(|&start| start <= i) - 1,
        };
        f(&parts[k][i - starts[k]], k)
    }));
}
