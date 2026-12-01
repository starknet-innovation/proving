use std::borrow::Cow;
use std::sync::Arc;

use circuits::circuit::{
    Add, BlakeGGate, Circuit, Eq, M31ToU32, Mul, Permutation, PointwiseMul, Sub, TripleXor,
};
use circuits::context::FinalizedContext;
use circuits::ivalue::IValue;
use circuits_stark_verifier::order_hash_map::OrderedHashMap;
use itertools::zip_eq;
#[cfg(feature = "prover")]
use stwo::core::fields::m31::BaseField;
#[cfg(feature = "prover")]
use stwo::core::poly::circle::CanonicCoset;
#[cfg(feature = "prover")]
use stwo::core::vcs::blake2_hash::Blake2sHash;
#[cfg(feature = "prover")]
use stwo::core::vcs_lifted::blake2_merkle::Blake2sM31MerkleChannel;
#[cfg(feature = "prover")]
use stwo::prover::CommitmentTreeProver;
#[cfg(feature = "prover")]
use stwo::prover::backend::simd::SimdBackend;
#[cfg(feature = "prover")]
use stwo::prover::backend::simd::m31::PackedM31;
#[cfg(feature = "prover")]
use stwo::prover::backend::{Backend, Col, Column};
#[cfg(feature = "prover")]
use stwo::prover::mempool::BaseColumnPool;
#[cfg(feature = "prover")]
use stwo::prover::poly::BitReversedOrder;
#[cfg(feature = "prover")]
use stwo::prover::poly::circle::{CircleEvaluation, PolyOps};
pub use stwo_cairo_common::preprocessed_columns::blake::BLAKE_SIGMA;
use stwo_constraint_framework::preprocessed_columns::PreProcessedColumnId;

#[cfg(feature = "prover")]
use crate::N_LANES;
use crate::Qm31OpsTraceGenerator;
use crate::finalize::{ComponentSizes, pad_context};

#[cfg(feature = "prover")]
#[cfg(test)]
#[path = "preprocessed_test.rs"]
pub mod test;

const N_OP_CODES: usize = 4;

/// Declares one padded AIR component's preprocessed columns, in commitment order: one column per
/// field, under the field's name as the column id.
///
/// The ids and the fields holding the values they label are one list, so no edit can pair a
/// column with the wrong id.
macro_rules! define_preprocessed_columns {
    ($struct_name:ident, $column_ids_array_name:ident, [$($field:ident),+ $(,)?]) => {
        const $column_ids_array_name: &[&str] = &[$(stringify!($field)),+];

        /// Defaults to every column empty, to be filled by the component's gates.
        #[derive(Default)]
        struct $struct_name {
            $($field: Vec<usize>),+
        }

        impl From<[Vec<usize>; $column_ids_array_name.len()]> for $struct_name {
            /// For components whose columns are filled by index rather than by name.
            fn from(columns: [Vec<usize>; $column_ids_array_name.len()]) -> Self {
                let [$($field),+] = columns;
                Self { $($field),+ }
            }
        }

        impl $struct_name {
            /// Pushes every column under its id, in commitment order.
            fn push_to(self, pp_trace: &mut PreProcessedTrace) {
                for (id, column) in
                    zip_eq($column_ids_array_name.iter().copied(), [$(self.$field),+])
                {
                    pp_trace.push_column(PreProcessedColumnId { id: id.to_owned() }, column);
                }
            }
        }
    };
}

define_preprocessed_columns!(EqColumns, EQ_COLUMN_IDS, [eq_in0_address, eq_in1_address]);
define_preprocessed_columns!(
    Qm31OpsColumns,
    QM31_OPS_COLUMN_IDS,
    [
        qm31_ops_add_flag,
        qm31_ops_sub_flag,
        qm31_ops_mul_flag,
        qm31_ops_pointwise_mul_flag,
        qm31_ops_in0_address,
        qm31_ops_in1_address,
        qm31_ops_out_address,
        qm31_ops_mults
    ]
);
define_preprocessed_columns!(
    TripleXorColumns,
    TRIPLE_XOR_COLUMN_IDS,
    [
        triple_xor_input_addr_0,
        triple_xor_input_addr_1,
        triple_xor_input_addr_2,
        triple_xor_output_addr,
        triple_xor_multiplicity
    ]
);
define_preprocessed_columns!(
    M31ToU32Columns,
    M31_TO_U32_COLUMN_IDS,
    [m31_to_u32_input_addr, m31_to_u32_output_addr, m31_to_u32_multiplicity]
);
define_preprocessed_columns!(
    BlakeGGateColumns,
    BLAKE_G_GATE_COLUMN_IDS,
    [
        blake_g_gate_input_addr_a,
        blake_g_gate_input_addr_b,
        blake_g_gate_input_addr_c,
        blake_g_gate_input_addr_d,
        blake_g_gate_input_addr_f0,
        blake_g_gate_input_addr_f1,
        blake_g_gate_output_addr_a,
        blake_g_gate_output_addr_b,
        blake_g_gate_output_addr_c,
        blake_g_gate_output_addr_d,
        blake_g_gate_multiplicity
    ]
);

// The two components that fill their columns by index rather than by name.
const N_QM31_OPS_PP_COLUMNS: usize = QM31_OPS_COLUMN_IDS.len();
const N_M31_TO_U32_PP_COLUMNS: usize = M31_TO_U32_COLUMN_IDS.len();

/// Bit widths of the bitwise-XOR lookup tables (three columns each; a table of `n` bits has
/// `2^(2n)` rows).
const XOR_TABLE_N_BITS: [u32; 5] = [4, 7, 8, 9, 10];
/// Log size of the sequence column (`0..2^n`, used by `range_check_16`).
const SEQ_LOG_SIZE: u32 = 16;

/// A fixed column's per-row value, as a function of the column's log size.
/// `BaseField::from(value)` for a compact column's value, inlined here: the same
/// [`BaseField::reduce`] formula, so the result is identical, but the per-element conversion of a
/// regrown column no longer goes through an out-of-line call and the loops over a column vectorize.
#[inline(always)]
fn field_of(value: usize) -> BaseField {
    let value = value as u64;
    BaseField::from_u32_unchecked(
        (((((value >> 31) + value + 1) >> 31) + value) & (stwo::core::fields::m31::P as u64)) as u32,
    )
}

fn seq(_log_size: u32, row: usize) -> usize {
    row
}
// Row `i` of a `bitwise_xor_{n}` table (`2^(2n)` rows, so `n` is half the log size) pairs
// `rhs = i >> n` with `lhs = i & (2^n - 1)`.
fn xor_rhs(log_size: u32, row: usize) -> usize {
    row >> (log_size / 2)
}
fn xor_lhs(log_size: u32, row: usize) -> usize {
    row & ((1 << (log_size / 2)) - 1)
}
fn xor_result(log_size: u32, row: usize) -> usize {
    xor_lhs(log_size, row) ^ xor_rhs(log_size, row)
}

/// The value formula of a fixed lookup-table column (see [`fixed_columns`]), as an explicit kind
/// so that a generated column ([`CompactColumn::Fixed`]) compares and prints by kind rather than
/// by function pointer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FixedColumnKind {
    /// The sequence column (`0..2^n`, used by `range_check_16`).
    Seq,
    /// The `rhs = row >> n` column of a `bitwise_xor_{n}` table.
    XorRhs,
    /// The `lhs = row & (2^n - 1)` column of a `bitwise_xor_{n}` table.
    XorLhs,
    /// The `lhs ^ rhs` column of a `bitwise_xor_{n}` table.
    XorResult,
}

impl FixedColumnKind {
    /// The column's value at `row`, for a table of the given log size. Exactly the functions
    /// above.
    fn at(self, log_size: u32, row: usize) -> usize {
        match self {
            Self::Seq => seq(log_size, row),
            Self::XorRhs => xor_rhs(log_size, row),
            Self::XorLhs => xor_lhs(log_size, row),
            Self::XorResult => xor_result(log_size, row),
        }
    }
}

/// The fixed lookup-table columns, in commitment order: the sequence column, then the three
/// columns of the bitwise-XOR table of each bit width.
///
/// Each entry pairs an id and log size with the per-row value formula of the column it labels.
fn fixed_columns() -> impl Iterator<Item = (String, u32, FixedColumnKind)> {
    let xor_columns: [FixedColumnKind; 3] =
        [FixedColumnKind::XorRhs, FixedColumnKind::XorLhs, FixedColumnKind::XorResult];
    std::iter::once((format!("seq_{SEQ_LOG_SIZE}"), SEQ_LOG_SIZE, FixedColumnKind::Seq)).chain(
        XOR_TABLE_N_BITS.into_iter().flat_map(move |n_bits| {
            xor_columns
                .into_iter()
                .enumerate()
                .map(move |(i, kind)| (format!("bitwise_xor_{n_bits}_{i}"), 2 * n_bits, kind))
        }),
    )
}

/// The preprocessed-trace layout of a circuit whose components are padded to `sizes` (powers of
/// two), without building it: each column's log size, in commitment order. Matches what
/// [`PreprocessedCircuit::preprocess_circuit`] produces for such a circuit — both take the ids and
/// their order from the same generated lists, and each component's columns are as long as the
/// component.
pub fn layout_from_component_sizes(
    sizes: &ComponentSizes,
) -> OrderedHashMap<PreProcessedColumnId, u32> {
    let mut entries: Vec<(String, u32)> = vec![];
    let mut push = |ids: &[&str], size: usize| {
        assert!(size.is_power_of_two());
        entries.extend(ids.iter().map(|id| (id.to_string(), size.ilog2())));
    };
    // Order of components here must match `PreprocessedCircuit::from_finalized_circuit`.
    push(EQ_COLUMN_IDS, sizes.eq);
    push(QM31_OPS_COLUMN_IDS, sizes.qm31_ops);
    push(TRIPLE_XOR_COLUMN_IDS, sizes.triple_xor);
    push(M31_TO_U32_COLUMN_IDS, sizes.m31_to_u32);
    push(BLAKE_G_GATE_COLUMN_IDS, sizes.blake_g_gate);
    entries.extend(fixed_columns().map(|(id, log_size, _)| (id, log_size)));
    // The same order as `PreProcessedTrace::sort_by_size` (stable, so ties keep insertion order).
    entries.sort_by_key(|(_, log_size)| *log_size);
    entries.into_iter().map(|(id, log_size)| (PreProcessedColumnId { id }, log_size)).collect()
}

#[derive(Copy, Clone)]
enum OpCode {
    Add,
    Sub,
    Mul,
    PointwiseMul,
}

/// Adds the binary operation gates to the qm31 ops preprocessed trace.
fn fill_binary_op_columns(
    gates: impl IntoIterator<Item = (usize, usize, usize)>,
    op_code: OpCode,
    multiplicities: &[usize],
    columns: &mut [Vec<usize>; N_QM31_OPS_PP_COLUMNS],
) {
    let op_code_idx = op_code as usize;
    for (in0, in1, out) in gates {
        (0..N_OP_CODES).for_each(|i| {
            columns[i].push(if i == op_code_idx { 1 } else { 0 });
        });
        columns[4].push(in0);
        columns[5].push(in1);
        columns[6].push(out);
        // TODO(Gali): Consider negating the multiplicities.
        columns[7].push(multiplicities[out]);
    }
}

/// Implements a permutation gate with n inputs and n outputs using 2n Add gates.
///
/// Process:
/// 1. First n gates: Write inputs to permutation wire
///    - `permutation_wire = Add(0, input_i)` for each input i
/// 2. Next n gates: Read outputs from permutation wire
///    - `output_i = Add(0, permutation_wire)` for each output i
///
/// Using the same wire address for all the inputs with multiplicity 1 ensures that the outputs
/// are a permutation of the inputs.
fn fill_permutation_columns(
    gates: &[Permutation],
    multiplicities: &[usize],
    columns: &mut [Vec<usize>; N_QM31_OPS_PP_COLUMNS],
    first_unused_address: usize,
) {
    let add_op_code_idx = OpCode::Add as usize;
    let mut permutation_address = first_unused_address;
    for gate in gates.iter() {
        let inputs = &gate.inputs;
        let outputs = &gate.outputs;

        // Set flag to Add opcode.
        (0..N_OP_CODES).for_each(|i| {
            columns[i].extend(std::iter::repeat_n(
                (i == add_op_code_idx) as usize,
                inputs.len() + outputs.len(),
            ));
        });

        // TODO(alonf): Parallelize, and insert the above loop inside.
        for (&input, &output) in zip_eq(inputs, outputs) {
            // Input row.
            columns[4].push(0);
            columns[5].push(input);
            columns[6].push(permutation_address);
            columns[7].push(1);

            // Output row.
            columns[4].push(0);
            columns[5].push(permutation_address);
            columns[6].push(output);
            columns[7].push(multiplicities[output]);
        }

        permutation_address += 1;
    }
}

/// The circuit gates that map onto the qm31_ops component.
struct Qm31OpsGates<'a> {
    add: &'a [Add],
    sub: &'a [Sub],
    mul: &'a [Mul],
    pointwise_mul: &'a [PointwiseMul],
    permutation: &'a [Permutation],
}

/// Adds the preprocessed columns of qm31_ops component to the preprocessed trace. If the component
/// is empty, no columns are added. Preprocessed columns are in the following format:
/// | add_flag | sub_flag | mul_flag | pointwise_mul_flag | in0_address | in1_address | out_address | mults |
///
/// `n_vars` is the total number of circuit variables, used as the first unused wire address for the
/// permutation columns.
fn qm31_ops_preprocessed_columns(
    gates: Qm31OpsGates<'_>,
    n_vars: usize,
    multiplicities: &[usize],
) -> (Qm31OpsColumns, Qm31OpsTraceGenerator) {
    let Qm31OpsGates { add, sub, mul, pointwise_mul, permutation } = gates;
    let n_rows = add.len()
        + sub.len()
        + mul.len()
        + pointwise_mul.len()
        + permutation.iter().map(|gate| gate.inputs.len() + gate.outputs.len()).sum::<usize>();
    let mut qm31_ops_columns: [_; N_QM31_OPS_PP_COLUMNS] =
        std::array::from_fn(|_| Vec::with_capacity(n_rows));
    fill_binary_op_columns(
        add.iter().map(|gate| (gate.in0, gate.in1, gate.out)),
        OpCode::Add,
        multiplicities,
        &mut qm31_ops_columns,
    );
    fill_binary_op_columns(
        sub.iter().map(|gate| (gate.in0, gate.in1, gate.out)),
        OpCode::Sub,
        multiplicities,
        &mut qm31_ops_columns,
    );
    fill_binary_op_columns(
        mul.iter().map(|gate| (gate.in0, gate.in1, gate.out)),
        OpCode::Mul,
        multiplicities,
        &mut qm31_ops_columns,
    );
    fill_binary_op_columns(
        pointwise_mul.iter().map(|gate| (gate.in0, gate.in1, gate.out)),
        OpCode::PointwiseMul,
        multiplicities,
        &mut qm31_ops_columns,
    );
    let qm31_ops_trace_generator =
        Qm31OpsTraceGenerator { first_permutation_row: qm31_ops_columns[0].len() };

    fill_permutation_columns(permutation, multiplicities, &mut qm31_ops_columns, n_vars);

    (Qm31OpsColumns::from(qm31_ops_columns), qm31_ops_trace_generator)
}

fn qm31_ops_compact_columns(
    gates: Qm31OpsGates<'_>,
    n_vars: usize,
    multiplicities: &[usize],
) -> Option<(Vec<CompactColumn>, Qm31OpsTraceGenerator)> {
    let Qm31OpsGates { add, sub, mul, pointwise_mul, permutation } = gates;
    let n_permutation_rows =
        permutation.iter().map(|gate| gate.inputs.len() + gate.outputs.len()).sum::<usize>();
    let n_binary_rows = add.len() + sub.len() + mul.len() + pointwise_mul.len();
    let n_rows = n_binary_rows + n_permutation_rows;
    let mut addresses: [Vec<u32>; 4] = std::array::from_fn(|_| Vec::with_capacity(n_rows));
    let mut wide = false;
    let mut push = |columns: &mut [Vec<u32>; 4], values: [usize; 4]| {
        for (column, value) in columns.iter_mut().zip(values) {
            wide |= value > u32::MAX as usize;
            column.push(value as u32);
        }
    };
    let mut flag_runs = [vec![], vec![], vec![], vec![]];
    let mut row = 0;
    let binary: [(OpCode, &mut dyn Iterator<Item = (usize, usize, usize)>); 4] = [
        (OpCode::Add, &mut add.iter().map(|gate| (gate.in0, gate.in1, gate.out))),
        (OpCode::Sub, &mut sub.iter().map(|gate| (gate.in0, gate.in1, gate.out))),
        (OpCode::Mul, &mut mul.iter().map(|gate| (gate.in0, gate.in1, gate.out))),
        (
            OpCode::PointwiseMul,
            &mut pointwise_mul.iter().map(|gate| (gate.in0, gate.in1, gate.out)),
        ),
    ];
    for (op_code, gates) in binary {
        let start = row;
        for (in0, in1, out) in gates {
            push(&mut addresses, [in0, in1, out, multiplicities[out]]);
            row += 1;
        }
        flag_runs[op_code as usize].push((start, row));
    }
    let qm31_ops_trace_generator = Qm31OpsTraceGenerator { first_permutation_row: row };
    flag_runs[OpCode::Add as usize].push((row, n_rows));
    let mut permutation_address = n_vars;
    for gate in permutation {
        for (&input, &output) in zip_eq(&gate.inputs, &gate.outputs) {
            push(&mut addresses, [0, input, permutation_address, 1]);
            push(&mut addresses, [0, permutation_address, output, multiplicities[output]]);
        }
        permutation_address += 1;
    }
    if wide {
        return None;
    }
    let flags = flag_runs.into_iter().map(|runs| {
        let mut words = vec![0_u64; n_rows.div_ceil(64)];
        for (start, end) in runs {
            for row in start..end {
                words[row / 64] |= 1 << (row % 64);
            }
        }
        CompactColumn::Bits { len: n_rows, words }
    });
    let addresses = addresses.into_iter().map(compact_narrow);
    Some((flags.chain(addresses).collect(), qm31_ops_trace_generator))
}

fn blake_g_gate_compact_columns(
    blake_g_gate: &[BlakeGGate],
    multiplicities: &[usize],
) -> Option<Vec<CompactColumn>> {
    let mut columns: [Vec<u32>; 11] = std::array::from_fn(|_| Vec::with_capacity(blake_g_gate.len()));
    let mut wide = false;
    for BlakeGGate {
        input_a,
        input_b,
        input_c,
        input_d,
        input_f0,
        input_f1,
        out_a,
        out_b,
        out_c,
        out_d,
    } in blake_g_gate.iter()
    {
        let mult = multiplicities[*out_a];
        for y in [out_b, out_c, out_d] {
            assert_eq!(
                multiplicities[*y], mult,
                "BlakeGGate output multiplicities must be identical"
            );
        }
        let values = [
            *input_a, *input_b, *input_c, *input_d, *input_f0, *input_f1, *out_a, *out_b, *out_c,
            *out_d, mult,
        ];
        for (column, value) in columns.iter_mut().zip(values) {
            wide |= value > u32::MAX as usize;
            column.push(value as u32);
        }
    }
    if wide {
        return None;
    }
    Some(columns.into_iter().map(compact_narrow).collect())
}

fn compact_narrow(values: Vec<u32>) -> CompactColumn {
    if values.iter().all(|&value| value <= 1) {
        let mut words = vec![0_u64; values.len().div_ceil(64)];
        for (row, &value) in values.iter().enumerate() {
            words[row / 64] |= (value as u64) << (row % 64);
        }
        CompactColumn::Bits { len: values.len(), words }
    } else {
        CompactColumn::Narrow(values)
    }
}

/// Adds the preprocessed columns of eq component to the preprocessed trace. If the component
/// is empty, no columns are added. Preprocessed columns are in the following format:
/// | in0_address | in1_address |
fn eq_preprocessed_columns(eq: &[Eq]) -> EqColumns {
    let mut columns = EqColumns::default();
    for Eq { in0, in1 } in eq {
        columns.eq_in0_address.push(*in0);
        columns.eq_in1_address.push(*in1);
    }

    columns
}

/// Adds TripleXor gates to the preprocessed trace. Preprocessed columns are in the format:
/// | input_addr_0 | input_addr_1 | input_addr_2 | output_addr | multiplicity |
fn triple_xor_preprocessed_columns(
    triple_xor: &[TripleXor],
    multiplicities: &[usize],
) -> TripleXorColumns {
    let mut columns = TripleXorColumns::default();
    for TripleXor { input_a, input_b, input_c, out } in triple_xor.iter() {
        columns.triple_xor_input_addr_0.push(*input_a);
        columns.triple_xor_input_addr_1.push(*input_b);
        columns.triple_xor_input_addr_2.push(*input_c);
        columns.triple_xor_output_addr.push(*out);
        columns.triple_xor_multiplicity.push(multiplicities[*out]);
    }

    columns
}

/// Adds M31ToU32 gates to preprocessed trace columns.
/// | input_address | output_address | multiplicity |
fn fill_m31_to_u32_columns(
    gates: &[M31ToU32],
    multiplicities: &[usize],
    columns: &mut [Vec<usize>; N_M31_TO_U32_PP_COLUMNS],
) {
    for M31ToU32 { input, out } in gates.iter() {
        columns[0].push(*input);
        columns[1].push(*out);
        columns[2].push(multiplicities[*out]);
    }
}

fn m31_to_u32_preprocessed_columns(
    m31_to_u32: &[M31ToU32],
    multiplicities: &[usize],
) -> M31ToU32Columns {
    let mut columns: [_; N_M31_TO_U32_PP_COLUMNS] = std::array::from_fn(|_| vec![]);
    fill_m31_to_u32_columns(m31_to_u32, multiplicities, &mut columns);

    M31ToU32Columns::from(columns)
}

/// Adds BlakeGGate gates to the preprocessed trace. Preprocessed columns are in the format:
/// | input_addr_a | input_addr_b | input_addr_c | input_addr_d | input_addr_f0 | input_addr_f1 |
/// | output_addr_a | output_addr_b | output_addr_c | output_addr_d | multiplicity |
fn blake_g_gate_preprocessed_columns(
    blake_g_gate: &[BlakeGGate],
    multiplicities: &[usize],
) -> BlakeGGateColumns {
    let mut columns = BlakeGGateColumns::default();
    for BlakeGGate {
        input_a,
        input_b,
        input_c,
        input_d,
        input_f0,
        input_f1,
        out_a,
        out_b,
        out_c,
        out_d,
    } in blake_g_gate.iter()
    {
        columns.blake_g_gate_input_addr_a.push(*input_a);
        columns.blake_g_gate_input_addr_b.push(*input_b);
        columns.blake_g_gate_input_addr_c.push(*input_c);
        columns.blake_g_gate_input_addr_d.push(*input_d);
        columns.blake_g_gate_input_addr_f0.push(*input_f0);
        columns.blake_g_gate_input_addr_f1.push(*input_f1);
        columns.blake_g_gate_output_addr_a.push(*out_a);
        columns.blake_g_gate_output_addr_b.push(*out_b);
        columns.blake_g_gate_output_addr_c.push(*out_c);
        columns.blake_g_gate_output_addr_d.push(*out_d);

        // All four outputs of a Blake G gate share one multiplicity column. In the Blake
        // construction, each G output is consumed exactly once (by another G step or by the
        // triple-XOR).
        let mult = multiplicities[*out_a];
        for y in [out_b, out_c, out_d] {
            assert_eq!(
                multiplicities[*y], mult,
                "BlakeGGate output multiplicities must be identical"
            );
        }
        columns.blake_g_gate_multiplicity.push(mult);
    }

    columns
}

/// A preprocessed column, stored in the narrowest representation that reproduces its exact
/// `usize` values.
///
/// Narrowing is always checked: a value is stored at a smaller width only when it fits exactly,
/// so the column's values, length and order are identical to the materialized `Vec<usize>` it
/// replaces. A column containing any value above `u32::MAX` is kept `Wide`, unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CompactColumn {
    /// Every value fits in a `u32`.
    Narrow(Vec<u32>),
    /// General fallback: the column contains some value above `u32::MAX`.
    Wide(Vec<usize>),
    /// Every value is 0 or 1. `words` packs the rows LSB-first, 64 rows per word; `len` is the
    /// row count (the last word's bits past `len` are zero).
    Bits { len: usize, words: Vec<u64> },
    /// A fixed lookup-table column, expanded from its value formula instead of being stored.
    Fixed { log_size: u32, kind: FixedColumnKind },
}

impl CompactColumn {
    /// Compacts a materialized column into the narrowest representation holding its exact values.
    fn compact(column: Vec<usize>) -> Self {
        if column.iter().all(|&value| value <= 1) {
            // `value` is 0 or 1, so the `u64` conversion is lossless.
            let mut words = vec![0_u64; column.len().div_ceil(64)];
            for (row, &value) in column.iter().enumerate() {
                words[row / 64] |= (value as u64) << (row % 64);
            }
            return Self::Bits { len: column.len(), words };
        }
        let narrow: Result<Vec<u32>, _> =
            column.iter().map(|&value| u32::try_from(value)).collect();
        match narrow {
            Ok(narrow) => Self::Narrow(narrow),
            Err(_) => Self::Wide(column),
        }
    }

    /// The number of rows in the column.
    fn len(&self) -> usize {
        match self {
            Self::Narrow(values) => values.len(),
            Self::Wide(values) => values.len(),
            Self::Bits { len, .. } => *len,
            Self::Fixed { log_size, .. } => 1_usize << log_size,
        }
    }

    /// The value at `row`, without any allocation. The narrow case, that of the address and
    /// multiplicity columns the witness writers read per lane, is inlined into its reader; the
    /// other kinds go through [`Self::at_other`], so the per-lane read is not an out-of-line call.
    #[inline(always)]
    fn at(&self, row: usize) -> usize {
        match self {
            // A `u32` always fits a `usize` on the 64-bit targets this prover builds for; the
            // conversion is the same as before, only no longer behind a call.
            Self::Narrow(values) => usize::try_from(values[row]).expect("value originally fit usize"),
            _ => self.at_other(row),
        }
    }

    /// [`Self::at`] for the kinds other than `Narrow`.
    #[inline(never)]
    fn at_other(&self, row: usize) -> usize {
        match self {
            Self::Narrow(values) => usize::try_from(values[row]).expect("value originally fit usize"),
            Self::Wide(values) => values[row],
            Self::Bits { words, .. } => ((words[row / 64] >> (row % 64)) & 1) as usize,
            Self::Fixed { log_size, kind } => kind.at(*log_size, row),
        }
    }

    /// Materializes the column's exact values.
    fn to_vec(&self) -> Vec<usize> {
        use rayon::prelude::*;
        // In parallel: the circuit witness writers materialize these columns (8.4M rows for
        // qm31_ops) on the proof's critical path, right after the verifier fill.
        match self {
            Self::Narrow(values) => values.par_iter().map(|&value| usize::try_from(value).expect("value originally fit usize")).collect(),
            Self::Wide(values) => values.clone(),
            _ => (0..self.len()).into_par_iter().map(|row| self.at(row)).collect(),
        }
    }

    /// Expands the column directly to a field column, with no intermediate `usize` array. Every
    /// value goes through the same `BaseField::from(usize)` conversion as a materialized column.
    #[cfg(feature = "prover")]
    fn to_field_column<B: Backend>(&self) -> Col<B, BaseField> {
        match self {
            Self::Narrow(values) => Col::<B, BaseField>::from_iter(
                values.iter().map(|&value| field_of(usize::try_from(value).expect("value originally fit usize"))),
            ),
            Self::Wide(values) => {
                Col::<B, BaseField>::from_iter(values.iter().cloned().map(field_of))
            }
            _ => Col::<B, BaseField>::from_iter(
                (0..self.len()).map(|row| field_of(self.at(row))),
            ),
        }
    }

    /// Expands the column directly to packed field elements, with no intermediate `usize` array.
    /// Like `chunks_exact(N_LANES)`, a partial trailing chunk is dropped.
    #[cfg(feature = "prover")]
    fn to_packed_column(&self) -> Vec<PackedM31> {
        use rayon::prelude::*;
        match self {
            Self::Narrow(values) => values
                .par_chunks_exact(N_LANES)
                .map(|c| {
                    PackedM31::from_array(std::array::from_fn(|i| {
                        field_of(usize::try_from(c[i]).expect("value originally fit usize"))
                    }))
                })
                .collect(),
            Self::Wide(values) => values
                .par_chunks_exact(N_LANES)
                .map(|c| PackedM31::from_array(std::array::from_fn(|i| field_of(c[i]))))
                .collect(),
            _ => (0..self.len() / N_LANES)
                .into_par_iter()
                .map(|chunk| {
                    PackedM31::from_array(std::array::from_fn(|i| {
                        field_of(self.at(chunk * N_LANES + i))
                    }))
                })
                .collect(),
        }
    }
}

/// A preprocessed column read in place, see [`PreProcessedTrace::column_rows`].
pub struct ColumnRows<'a>(&'a CompactColumn);

impl ColumnRows<'_> {
    /// The number of rows in the column.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the column has no rows.
    pub fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    /// The value at `row`: `get_column(id)[row]`.
    #[inline(always)]
    pub fn at(&self, row: usize) -> usize {
        self.0.at(row)
    }

    /// The packed field values of rows `first..first + N_LANES`: `M31::from` of [`Self::at`] in
    /// each lane, loaded straight from the stored words of a narrow column (`M31::from(u32)` and
    /// `M31::from(usize)` reduce a value that fits a `u32` alike).
    #[cfg(feature = "prover")]
    #[inline(always)]
    pub fn packed_m31_at(&self, first: usize) -> PackedM31 {
        match self.0 {
            CompactColumn::Narrow(values) => {
                let values: &[u32; N_LANES] =
                    values[first..first + N_LANES].try_into().expect("N_LANES rows");
                PackedM31::from_array(values.map(BaseField::from))
            }
            column => PackedM31::from_array(std::array::from_fn(|lane| {
                BaseField::from(column.at(first + lane))
            })),
        }
    }
}

/// Columns materialized ahead of their witness writer by [`PreProcessedTrace::warm_columns`], with
/// the address of their trace: [`PreProcessedTrace::get_column`] takes each one once, so it is
/// freed when the writer drops it, as a column it built itself would be.
static WARM_COLUMNS: std::sync::Mutex<Vec<(usize, PreProcessedColumnId, Vec<usize>)>> =
    std::sync::Mutex::new(Vec::new());

/// A collection of preprocessed columns, whose values are publicly acknowledged, and independent of
/// the proof.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreProcessedTrace {
    columns: OrderedHashMap<PreProcessedColumnId, CompactColumn>,
}

impl PreProcessedTrace {
    fn push_column(&mut self, id: PreProcessedColumnId, column: Vec<usize>) {
        self.push_compact_column(id, CompactColumn::compact(column));
    }

    fn push_compact_column(&mut self, id: PreProcessedColumnId, column: CompactColumn) {
        assert!(
            self.columns.insert(id.clone(), column).is_none(),
            "Duplicate preprocessed column id: {id:?}"
        );
    }

    /// Sorts preprocessed columns by size (ascending), preserving original order for ties.
    fn sort_by_size(&mut self) {
        // `IndexMap::sort_by` is a stable sort, so ties keep insertion order.
        self.columns.sort_by(|_, c1, _, c2| c1.len().cmp(&c2.len()));
    }
    /// Adds preprocessed columns that are fixed lookup tables, independent of the circuit's gates.
    ///
    /// Unlike the per-component helpers (e.g. `eq_preprocessed_columns`), these columns do not
    /// depend on the circuit gates or their multiplicities. They provide constant lookup
    /// infrastructure referenced by certain components:
    /// - `seq_16`: the sequence `0..2^16`, used by `range_check_16`.
    /// - `bitwise_xor_{n}_{0,1,2}`: three columns per bit width n, where `_0` and `_1` run over
    ///   every ordered pair of n-bit values (`rhs`, `lhs`) and `_2` holds their XOR, used by the
    ///   `VerifyBitwiseXor` components.
    fn add_fixed_preprocessed_columns(pp_trace: &mut PreProcessedTrace) {
        // The fixed columns are generated from their value formulas, never materialized.
        for (id, log_size, kind) in fixed_columns() {
            let column = CompactColumn::Fixed { log_size, kind };
            pp_trace.push_compact_column(PreProcessedColumnId { id }, column);
        }
    }

    pub fn log_sizes(&self) -> OrderedHashMap<PreProcessedColumnId, u32> {
        self.columns.iter().map(|(id, column)| (id.clone(), column.len().ilog2())).collect()
    }

    pub fn ids(&self) -> Vec<PreProcessedColumnId> {
        self.columns.keys().cloned().collect()
    }

    pub fn n_columns(&self) -> usize {
        self.columns.len()
    }

    #[cfg(feature = "prover")]
    pub fn get_trace<B: Backend>(&self) -> Vec<CircleEvaluation<B, BaseField, BitReversedOrder>> {
        use rayon::prelude::*;

        let to_evaluation = |column: &CompactColumn| {
            let col = column.to_field_column::<B>();
            CircleEvaluation::new(CanonicCoset::new(col.len().ilog2()).circle_domain(), col)
        };

        // The columns are converted independently; the order of the result is that of the map.
        let columns: Vec<&CompactColumn> = self.columns.values().collect();
        columns.into_par_iter().map(to_evaluation).collect()
    }

    /// The column's exact values. `Wide` columns are borrowed in place; compact and generated
    /// columns are materialized on each call (no cache, so nothing extra is retained).
    pub fn get_column(&self, id: &PreProcessedColumnId) -> Cow<'_, [usize]> {
        let column =
            self.columns.get(id).unwrap_or_else(|| panic!("Missing preprocessed column {id:?}"));
        match column {
            CompactColumn::Wide(values) => Cow::Borrowed(values.as_slice()),
            _ => {
                // A column materialized ahead by `warm_columns` is taken (once) instead.
                let key = self as *const Self as usize;
                let warm = {
                    let mut warm = WARM_COLUMNS.lock().unwrap();
                    let position = warm.iter().position(|(k, warm_id, _)| *k == key && warm_id == id);
                    position.map(|position| warm.swap_remove(position).2)
                };
                Cow::Owned(warm.unwrap_or_else(|| column.to_vec()))
            }
        }
    }

    /// Materializes the columns `ids` as [`Self::get_column`] does, on the thread pool and ahead of
    /// their reader: its `get_column` then takes each one instead of building it. Called beside the
    /// mostly sequential verifier-circuit fill, whose idle workers would otherwise wait.
    pub fn warm_columns(&self, ids: &[PreProcessedColumnId]) {
        use rayon::prelude::*;
        let key = self as *const Self as usize;
        let warm: Vec<(usize, PreProcessedColumnId, Vec<usize>)> = ids
            .par_iter()
            .filter_map(|id| match self.columns.get(id)? {
                CompactColumn::Wide(_) => None,
                column => Some((key, id.clone(), column.to_vec())),
            })
            .collect();
        WARM_COLUMNS.lock().unwrap().extend(warm);
    }

    /// The values of the column `id`, read in place one row at a time: those of
    /// [`Self::get_column`], with no materialized copy, for a writer that reads each row once.
    pub fn column_rows(&self, id: &PreProcessedColumnId) -> ColumnRows<'_> {
        ColumnRows(
            self.columns.get(id).unwrap_or_else(|| panic!("Missing preprocessed column {id:?}")),
        )
    }

    #[cfg(feature = "prover")]
    pub fn get_packed_column(&self, id: &PreProcessedColumnId) -> Vec<PackedM31> {
        self.columns
            .get(id)
            .unwrap_or_else(|| panic!("Missing preprocessed column {id:?}"))
            .to_packed_column()
    }
}

/// The `index`-th column of a [`PreProcessedTrace`], as the trace values a committed column
/// reproduces on demand instead of keeping a stripe of its extension: the same values, in the same
/// order, as that column of [`PreProcessedTrace::get_trace`].
#[cfg(feature = "prover")]
pub struct PreprocessedColumnSource {
    trace: Arc<PreProcessedTrace>,
    index: usize,
}

#[cfg(feature = "prover")]
impl PreprocessedColumnSource {
    /// A source for every column of `trace`, in the order of [`PreProcessedTrace::get_trace`].
    pub fn all(trace: &Arc<PreProcessedTrace>) -> Vec<stwo::prover::SharedTraceSource> {
        (0..trace.n_columns())
            .map(|index| {
                Arc::new(Self { trace: trace.clone(), index }) as stwo::prover::SharedTraceSource
            })
            .collect()
    }

    fn column(&self) -> &CompactColumn {
        self.trace.columns.get_index(self.index).expect("the column exists").1
    }
}

#[cfg(feature = "prover")]
impl stwo::prover::TraceSource for PreprocessedColumnSource {
    fn log_size(&self) -> u32 {
        self.column().len().ilog2()
    }

    fn write_values(&self, dst: &mut [BaseField]) {
        // The same `BaseField::from(usize)` conversion as `CompactColumn::to_field_column`.
        let column = self.column();
        assert_eq!(dst.len(), column.len());
        write_compact_rows(column, 0, dst);
    }

    fn write_rows(&self, first: usize, dst: &mut [BaseField]) {
        // The conversions of `write_values`, for the rows `first..first + dst.len()`.
        let column = self.column();
        assert!(first + dst.len() <= column.len());
        write_compact_rows(column, first, dst);
    }
}

/// Writes `field_of(column.at(row))` for the rows `first..first + dst.len()`, with the variant (and
/// a fixed column's formula) matched once per call instead of once per row.
fn write_compact_rows(column: &CompactColumn, first: usize, dst: &mut [BaseField]) {
    let rows = first..first + dst.len();
    match column {
        CompactColumn::Narrow(values) => {
            for (value, &narrow) in dst.iter_mut().zip(&values[rows]) {
                *value = field_of(usize::try_from(narrow).expect("value originally fit usize"));
            }
        }
        CompactColumn::Wide(values) => {
            for (value, &wide) in dst.iter_mut().zip(&values[rows]) {
                *value = field_of(wide);
            }
        }
        CompactColumn::Bits { words, .. } => {
            for (row, value) in rows.zip(dst.iter_mut()) {
                *value = field_of(((words[row / 64] >> (row % 64)) & 1) as usize);
            }
        }
        &CompactColumn::Fixed { log_size, kind } => match kind {
            FixedColumnKind::Seq => {
                for (row, value) in rows.zip(dst.iter_mut()) {
                    *value = field_of(seq(log_size, row));
                }
            }
            FixedColumnKind::XorRhs => {
                for (row, value) in rows.zip(dst.iter_mut()) {
                    *value = field_of(xor_rhs(log_size, row));
                }
            }
            FixedColumnKind::XorLhs => {
                for (row, value) in rows.zip(dst.iter_mut()) {
                    *value = field_of(xor_lhs(log_size, row));
                }
            }
            FixedColumnKind::XorResult => {
                for (row, value) in rows.zip(dst.iter_mut()) {
                    *value = field_of(xor_result(log_size, row));
                }
            }
        },
    }
}

/// A finalized circuit ready for proving: its fixed preprocessed trace together with the
/// parameters derived from the circuit's structure.
#[derive(Debug, PartialEq)]
pub struct PreprocessedCircuit {
    /// The fixed preprocessed trace columns, shared (via `Arc`) between the prover and the
    /// components that read them during witness generation.
    pub preprocessed_trace: Arc<PreProcessedTrace>,
    /// Log2 of the circuit's base trace size, this is the largest preprocessed column log size.
    pub trace_log_size: u32,
    /// Index of the first permutation row in the qm31_ops component, i.e. the number of
    /// (non-permutation) binary-op rows that precede the permutation rows.
    pub first_permutation_row: usize,
    /// Number of public output values of the circuit (excluding the output gate of the `u` wire).
    pub n_outputs: usize,
    /// The number of variables of the padded circuit: a context filling it can reserve its values
    /// once instead of growing them (each growth copied all the values so far).
    pub n_vars: usize,
    /// The number of gates of each kind in the padded circuit, in the order of
    /// [`circuits::context::Context::reserve_gates`]: a context filling it reserves its gate
    /// vectors once, as it does its values.
    pub gate_counts: [usize; 10],
}

impl PreprocessedCircuit {
    /// Finalizes the context, then builds the preprocessed circuit.
    pub fn preprocess_circuit(context: &mut FinalizedContext<impl IValue>) -> Self {
        // The circuit is read after padding here, so it is kept.
        context.keep_on_padding();
        pad_context(context);
        Self::from_finalized_circuit(context.circuit())
    }

    /// The Merkle root of this circuit's preprocessed trace, committed exactly as
    /// [`stwo::prover::CommitmentTreeProver`] does inside the circuit prover, so the result equals
    /// tree 0's commitment in a proof of this circuit.
    ///
    /// `log_blowup_factor` is the circuit prover's blowup (the one in the proof's `PcsConfig`),
    /// which also fixes the lifting log size at `trace_log_size + log_blowup_factor`.
    #[cfg(feature = "prover")]
    pub fn preprocessed_root(&self, log_blowup_factor: u32) -> Blake2sHash {
        let lifting_log_size = self.trace_log_size + log_blowup_factor;
        let twiddles = SimdBackend::precompute_twiddles(
            CanonicCoset::new(lifting_log_size).circle_domain().half_coset,
        );
        let preprocessed_trace = self.preprocessed_trace.get_trace::<SimdBackend>();
        let preprocessed_trace_polys =
            SimdBackend::interpolate_columns(preprocessed_trace, &twiddles);
        let preprocessed_tree = CommitmentTreeProver::<SimdBackend, Blake2sM31MerkleChannel>::new(
            preprocessed_trace_polys,
            log_blowup_factor,
            &twiddles,
            true,
            lifting_log_size,
            &BaseColumnPool::<SimdBackend>::new(),
        );
        preprocessed_tree.commitment.root()
    }

    /// Builds the preprocessed circuit data (trace + params) from a finalized circuit.
    pub fn from_finalized_circuit(circuit: &Circuit) -> Self {
        let mut pp_trace = PreProcessedTrace::default();

        // Adjust multiplicities to account for the use of the constant 0 in the permutation gate
        // implementation. See `fill_permutation_columns` for details.
        // Only the uses are read; they are counted on this thread (see the components below).
        let mut multiplicities = circuit.count_uses();
        let additional_zero_multiplicity: usize =
            circuit.permutation.iter().map(|gate| gate.inputs.len() + gate.outputs.len()).sum();
        multiplicities[0] += additional_zero_multiplicity;

        let Circuit {
            n_vars,
            add,
            sub,
            mul,
            pointwise_mul,
            permutation,
            eq,
            triple_xor,
            m31_to_u32,
            blake_g_gate,
            output,
        } = circuit;

        // Add Eq columns.
        // The components' columns are built independently and pushed in the fixed order.
        let multiplicities = &multiplicities;
        // The components are built one after the other on this thread. This runs beside the Cairo
        // proof: a long branch handed to the pool would be picked up by a Cairo worker waiting in
        // its own join, which then holds up the Cairo commitment until the branch finishes.
        let eq_columns = {
            let mut trace = PreProcessedTrace::default();
            eq_preprocessed_columns(eq).push_to(&mut trace);
            trace
        };
        let (qm31_ops_columns, qm31_ops_trace_generator) = {
            let gates = || Qm31OpsGates { add, sub, mul, pointwise_mul, permutation };
            let mut trace = PreProcessedTrace::default();
            let generator = match qm31_ops_compact_columns(gates(), *n_vars, multiplicities) {
                Some((columns, generator)) => {
                    for (id, column) in zip_eq(QM31_OPS_COLUMN_IDS.iter().copied(), columns) {
                        trace.push_compact_column(PreProcessedColumnId { id: id.to_owned() }, column);
                    }
                    generator
                }
                None => {
                    let (columns, generator) =
                        qm31_ops_preprocessed_columns(gates(), *n_vars, multiplicities);
                    columns.push_to(&mut trace);
                    generator
                }
            };
            (trace, generator)
        };
        let triple_xor_columns = {
            let mut trace = PreProcessedTrace::default();
            triple_xor_preprocessed_columns(triple_xor, multiplicities).push_to(&mut trace);
            trace
        };
        let m31_to_u32_columns = {
            let mut trace = PreProcessedTrace::default();
            m31_to_u32_preprocessed_columns(m31_to_u32, multiplicities).push_to(&mut trace);
            trace
        };
        let blake_g_gate_columns = {
            let mut trace = PreProcessedTrace::default();
            match blake_g_gate_compact_columns(blake_g_gate, multiplicities) {
                Some(columns) => {
                    for (id, column) in zip_eq(BLAKE_G_GATE_COLUMN_IDS.iter().copied(), columns) {
                        trace.push_compact_column(PreProcessedColumnId { id: id.to_owned() }, column);
                    }
                }
                None => blake_g_gate_preprocessed_columns(blake_g_gate, multiplicities).push_to(&mut trace),
            }
            trace
        };
        // Compact within each joined task, then merge by the original component order.
        // A completed component no longer retains its full-width staging columns while
        // another component is still being built.
        for component in [eq_columns, qm31_ops_columns, triple_xor_columns,
            m31_to_u32_columns, blake_g_gate_columns] {
            for (id, column) in component.columns {
                pp_trace.push_compact_column(id, column);
            }
        }

        PreProcessedTrace::add_fixed_preprocessed_columns(&mut pp_trace);
        pp_trace.sort_by_size();

        // The log trace size is The largest preprocessed column log size.
        let trace_log_size = pp_trace.log_sizes().values().copied().max().unwrap();

        Self {
            preprocessed_trace: Arc::new(pp_trace),
            trace_log_size,
            first_permutation_row: qm31_ops_trace_generator.first_permutation_row,
            // Discard the output gate of the `u` wire.
            n_outputs: output.len() - 1,
            n_vars: circuit.n_vars,
            gate_counts: [
                add.len(),
                sub.len(),
                mul.len(),
                pointwise_mul.len(),
                eq.len(),
                triple_xor.len(),
                m31_to_u32.len(),
                blake_g_gate.len(),
                permutation.len(),
                output.len(),
            ],
        }
    }
}
