//! A checked cache of the public Cairo preprocessed tree's upper Merkle layers.
//!
//! Lower layers are omitted: decommitment regrows queried stripes and rehashes their leaf blocks
//! (`MerkleProverLifted::omitted_leaf_positions`). A hit requires the live columns to match the
//! exported fingerprint; otherwise the ordinary builder runs. Columns keep what
//! `CommitmentTreeProver::new` keeps: stripe 0 of large columns, everything for small ones.

mod data;

use std::any::{Any, TypeId};
use std::sync::Arc;

use rayon::prelude::*;
use stwo::core::fields::m31::BaseField;
use stwo::core::channel::MerkleChannel;
use stwo::core::poly::circle::CanonicCoset;
use stwo::core::vcs::blake2_hash::{Blake2sHash, Blake2sHasher};
use stwo::core::vcs_lifted::blake2_merkle::{Blake2sM31MerkleChannel, Blake2sMerkleHasher};
use stwo::prover::backend::BackendForChannel;
use stwo::prover::backend::simd::SimdBackend;
use stwo::prover::mempool::BaseColumnPool;
use stwo::prover::poly::BitReversedOrder;
use stwo::prover::poly::circle::{CircleEvaluation, PolyOps};
use stwo::prover::poly::twiddles::TwiddleTree;
use stwo::prover::vcs_lifted::ops::MerkleOpsLifted;
use stwo::prover::vcs_lifted::prover::MerkleProverLifted;
use stwo::prover::{CommitmentTreeProver, Poly};
use stwo_cairo_common::preprocessed_columns::preprocessed_trace::PreProcessedTrace;

use crate::witness::preprocessed_trace::gen_trace;

pub type CairoTree = CommitmentTreeProver<SimdBackend, Blake2sM31MerkleChannel>;
type Evaluation = CircleEvaluation<SimdBackend, BaseField, BitReversedOrder>;

pub fn cached_tree_for<MC: MerkleChannel + 'static>(
    trace: Arc<PreProcessedTrace>,
    log_blowup: u32,
    lifting: u32,
    twiddles: &TwiddleTree<SimdBackend>,
    pool: &BaseColumnPool<SimdBackend>,
) -> Option<CommitmentTreeProver<SimdBackend, MC>>
where
    SimdBackend: BackendForChannel<MC>,
{
    if TypeId::of::<MC>() != TypeId::of::<Blake2sM31MerkleChannel>() {
        return None;
    }
    let tree: Box<dyn Any> = Box::new(cached_cairo_tree(trace, log_blowup, lifting, twiddles, pool)?);
    tree.downcast::<CommitmentTreeProver<SimdBackend, MC>>().ok().map(|tree| *tree)
}

struct Warm {
    trace: Arc<PreProcessedTrace>,
    evals: Vec<Evaluation>,
    commitment: MerkleProverLifted<SimdBackend, Blake2sMerkleHasher>,
}

static WARM: std::sync::Mutex<Option<Warm>> = std::sync::Mutex::new(None);

pub fn warm(trace: Arc<PreProcessedTrace>) {
    let checked = checked(trace);
    if let (Some(warm), Ok(mut slot)) = (checked, WARM.lock()) {
        *slot = Some(warm);
    }
}

fn checked(trace: Arc<PreProcessedTrace>) -> Option<Warm> {
    let evals = gen_trace(trace.clone());
    if evals.len() != data::LOG_SIZES.len()
        || evals.iter().zip(data::LOG_SIZES).any(|(e, &s)| e.domain.log_size() != s)
    {
        return None;
    }
    let (fingerprint, commitment) = rayon::join(|| fingerprint(&evals), cached_commitment);
    if fingerprint != data::FINGERPRINT {
        return None;
    }
    Some(Warm { trace, evals, commitment: commitment? })
}

pub fn cached_cairo_tree(
    trace: Arc<PreProcessedTrace>,
    log_blowup: u32,
    lifting: u32,
    twiddles: &TwiddleTree<SimdBackend>,
    pool: &BaseColumnPool<SimdBackend>,
) -> Option<CairoTree> {
    if log_blowup != data::LOG_BLOWUP || lifting != data::LIFTING {
        return None;
    }
    let warmed = WARM.lock().ok().and_then(|mut slot| slot.take());
    let Warm { evals, commitment, .. } = match warmed {
        Some(warm) if Arc::ptr_eq(&warm.trace, &trace) => warm,
        _ => checked(trace)?,
    };
    let polys = SimdBackend::interpolate_columns(evals, twiddles);
    let polynomials = polys
        .into_par_iter()
        .map(|poly| {
            let log_size = poly.log_size();
            let domain = CanonicCoset::new(log_size + log_blowup).circle_domain();
            if log_size >= 10 {
                let mut values = pool.take_or_alloc(log_size);
                SimdBackend::evaluate_stripe_into(&poly, domain, twiddles, 0, &mut values);
                let mut evals = CircleEvaluation::new(
                    CanonicCoset::new(1).circle_domain(),
                    stwo::prover::backend::Column::zeros(2),
                );
                evals.values = values;
                evals.domain = domain;
                Poly::new(None, evals)
            } else {
                let buffer = pool.take_or_alloc(domain.log_size());
                let evals = SimdBackend::evaluate_into(&poly, domain, twiddles, buffer);
                Poly::new(Some(poly), evals)
            }
        })
        .collect();
    Some(CommitmentTreeProver { polynomials, commitment })
}

pub fn fingerprint(evals: &[Evaluation]) -> [u8; 32] {
    let digests: Vec<Blake2sHash> = evals
        .par_iter()
        .map(|e| {
            let mut state = Blake2sHasher::new();
            state.update(&e.domain.log_size().to_le_bytes());
            let values = e.values.as_slice();
            let head = values.len().min(1 << 10);
            for value in values[..head].iter().chain(values[head..].iter().step_by(1 << 8)) {
                state.update(&value.0.to_le_bytes());
            }
            state.finalize()
        })
        .collect();
    let mut state = Blake2sHasher::new();
    for d in &digests {
        state.update(&d.0);
    }
    state.finalize().0
}

/// The digits of base 93: printable ASCII but `#`, so that no `"#` ends the raw strings early.
const DIGITS: [u8; 256] = {
    let mut digits = [255_u8; 256];
    let mut byte = 0x21_usize;
    while byte < 0x7f {
        if byte != b'#' as usize {
            digits[byte] = (byte - 0x21 - (byte > b'#' as usize) as usize) as u8;
        }
        byte += 1;
    }
    digits
};

/// 16 base-93 digits, most significant first: 13 little-endian bytes.
fn decode_group(encoded: &[u8]) -> Option<[u8; 13]> {
    let mut value = 0_u128;
    for &byte in encoded {
        let digit = DIGITS[byte as usize];
        if digit == 255 {
            return None;
        }
        value = value * 93 + digit as u128;
    }
    (value >> 104 == 0).then(|| value.to_le_bytes()[..13].try_into().unwrap())
}

fn cached_commitment() -> Option<MerkleProverLifted<SimdBackend, Blake2sMerkleHasher>> {
    let encoded = data::BOUNDARY_B93.as_bytes();
    let n_bytes = 32usize << data::BOUNDARY_DEPTH;
    if encoded.len() != n_bytes.div_ceil(13) * 16 {
        return None;
    }
    let bytes = encoded
        .par_chunks_exact(16)
        .map(decode_group)
        .collect::<Option<Vec<_>>>()?
        .concat();
    let boundary = bytes[..n_bytes]
        .chunks_exact(32)
        .map(|hash| Blake2sHash(hash.try_into().unwrap()))
        .collect::<Vec<_>>();
    let mut layers = vec![boundary];
    for _ in 0..data::BOUNDARY_DEPTH {
        layers.push(<SimdBackend as MerkleOpsLifted<Blake2sMerkleHasher>>::build_next_layer(
            layers.last().unwrap(),
        ));
    }
    layers.reverse();
    if layers[0][0].0 != data::ROOT {
        return None;
    }
    layers.resize_with(data::LIFTING as usize + 1, Vec::new);
    Some(MerkleProverLifted { layers })
}
