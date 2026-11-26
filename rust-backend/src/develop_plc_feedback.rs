//! Execute a frozen develop PLC feedback effect under a one-shot journal claim.
//!
//! The owner serializes the actual endpoint and must independently verify the
//! durable run/result, exact layout and observed held cycle. A PLC readback
//! here gives exact field values, not physical timing or an atomic PLC update.

use std::num::NonZeroU64;

use jingchen_backend::plc_trigger::DetectedTrigger;
use sha2::{Digest, Sha256};

use crate::develop_plc_effects::{
    feedback_request_sha256, AttemptStatus, ClaimResult, CompletedWrite, EffectKind, JournalError,
    PlcEffectIntent, PlcEffectJournal, PlcEndpoint, RefusalReason, WriteObservation,
    MAX_REQUEST_PAYLOAD_BYTES,
};
use crate::develop_plc_output_plan::{Field, S7Write};
use crate::plc_transport::{PlcTransport, PlcWriteError};

const MAX_DB_BYTE: u32 = 0x1f_ffff;
const MAX_LAYOUT_BYTES: usize = 64 * 1024;
const MAX_WRITES: usize = 10;

/// Freeze the owner's canonical complete layout witness, including the
/// configuration identity and declared protocol. The payload fingerprint
/// separately binds this digest to the exact destination and ordered writes.
pub(crate) fn fingerprint_layout(canonical_layout: &[u8]) -> Result<[u8; 32], FeedbackError> {
    if canonical_layout.is_empty() || canonical_layout.len() > MAX_LAYOUT_BYTES {
        return Err(FeedbackError::InvalidLayout);
    }
    Ok(hash(
        b"jingchen/develop-plc/feedback-layout/v1\0",
        canonical_layout,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FeedbackFingerprints {
    pub(crate) request_sha256: [u8; 32],
    pub(crate) expected_readback_sha256: [u8; 32],
    pub(crate) request_payload: Vec<u8>,
}

pub(crate) fn feedback_fingerprints(
    endpoint: PlcEndpoint,
    kind: EffectKind,
    layout_sha256: [u8; 32],
    writes: &[S7Write],
) -> Result<FeedbackFingerprints, FeedbackError> {
    check_writes(endpoint, kind, writes)?;
    // Versioned encoding with a fixed tuple order. S7Write preserves each
    // exact field's operation, value bytes, address, and position.
    let payload = serde_json::to_vec(&(
        endpoint.plc_id,
        endpoint.endpoint,
        endpoint.rack,
        endpoint.slot,
        endpoint.db,
        kind as u8,
        layout_sha256,
        writes,
    ))
    .map_err(|_| FeedbackError::InvalidWrites)?;
    if payload.len() > MAX_REQUEST_PAYLOAD_BYTES {
        return Err(FeedbackError::InvalidWrites);
    }
    Ok(FeedbackFingerprints {
        request_sha256: feedback_request_sha256(&payload),
        expected_readback_sha256: hash(b"jingchen/develop-plc/feedback-readback/v1\0", &payload),
        request_payload: payload,
    })
}

fn hash(domain: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(payload);
    hasher.finalize().into()
}

/// This input comes from the live station owner and the verified durable run
/// or terminal result. In particular regenerated_writes must be rebuilt from
/// that layout and verdict, never copied from the stored intent or payload.
pub(crate) struct FeedbackWitness<'a> {
    pub(crate) endpoint: PlcEndpoint,
    pub(crate) kind: EffectKind,
    pub(crate) run_id: &'a str,
    pub(crate) trigger: DetectedTrigger,
    pub(crate) protocol_revision: NonZeroU64,
    pub(crate) source_evidence_sha256: [u8; 32],
    pub(crate) layout_sha256: [u8; 32],
    pub(crate) regenerated_writes: &'a [S7Write],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerificationPoint {
    BeforeWrites,
    AfterReadback,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FeedbackProblem {
    HeldCycle {
        point: VerificationPoint,
        detail: String,
    },
    StringHeader {
        field: Field,
        detail: String,
    },
    Write {
        field: Field,
        detail: String,
    },
    Readback {
        field: Field,
        detail: String,
    },
}

#[derive(Debug)]
pub(crate) enum FeedbackError {
    InvalidLayout,
    InvalidWrites,
    WitnessMismatch,
    Journal(JournalError),
    /// Retry only journal.record(completed) or inspect the exact intent.
    /// Transport custody has already been consumed.
    ReceiptPending {
        completed: CompletedWrite,
        error: JournalError,
    },
}

#[derive(Debug)]
pub(crate) enum FeedbackOutcome {
    Existing(AttemptStatus),
    Attempted {
        status: AttemptStatus,
        problem: Option<FeedbackProblem>,
    },
}

/// The caller must provide the existing owner-held transport for witness.endpoint
/// and a read-only verifier of the exact live route/held cycle. ResultCommit
/// assumes the caller verified the immutable business result before this call.
pub(crate) fn execute_feedback<T: PlcTransport>(
    journal: &mut PlcEffectJournal,
    io: &mut T,
    intent: PlcEffectIntent,
    stored_writes: &[S7Write],
    witness: &FeedbackWitness<'_>,
    mut verify: impl FnMut(VerificationPoint, &mut T) -> Result<(), String>,
) -> Result<FeedbackOutcome, FeedbackError> {
    if intent.endpoint != witness.endpoint
        || intent.kind != witness.kind
        || intent.run_id != witness.run_id
        || intent.trigger != witness.trigger
        || intent.protocol_revision != witness.protocol_revision
        || intent.source_evidence_sha256 != witness.source_evidence_sha256
        || stored_writes != witness.regenerated_writes
    {
        return Err(FeedbackError::WitnessMismatch);
    }
    let fingerprints = feedback_fingerprints(
        witness.endpoint,
        witness.kind,
        witness.layout_sha256,
        stored_writes,
    )?;
    if intent.request_payload != fingerprints.request_payload
        || intent.request_sha256 != fingerprints.request_sha256
        || intent.expected_readback_sha256 != fingerprints.expected_readback_sha256
    {
        return Err(FeedbackError::WitnessMismatch);
    }

    let claim = match journal.claim(intent).map_err(FeedbackError::Journal)? {
        ClaimResult::Existing(status) => return Ok(FeedbackOutcome::Existing(status)),
        ClaimResult::New(claim) => claim,
    };
    let mut problem = None;
    let completed = claim.handoff(|intent| {
        match send_and_verify(io, intent.endpoint.db, stored_writes, &mut verify) {
            Ok(()) => WriteObservation::ConfirmedReadback(fingerprints.expected_readback_sha256),
            Err((observation, error)) => {
                problem = Some(error);
                observation
            }
        }
    });
    let status = match journal.record(&completed) {
        Ok(status) => status,
        Err(error) => return Err(FeedbackError::ReceiptPending { completed, error }),
    };
    Ok(FeedbackOutcome::Attempted { status, problem })
}

type WriteFailure = (WriteObservation, FeedbackProblem);

fn preconditions_changed(problem: FeedbackProblem) -> WriteFailure {
    (WriteObservation::ProvenUnsent(RefusalReason::PreconditionsChanged), problem)
}

fn send_and_verify<T: PlcTransport>(
    io: &mut T,
    db: u16,
    writes: &[S7Write],
    verify: &mut impl FnMut(VerificationPoint, &mut T) -> Result<(), String>,
) -> Result<(), WriteFailure> {
    // Check every configured string to avoid publishing a prefix before
    // discovering a mismatched layout in a later field.
    for op in writes {
        if let S7Write::String {
            field,
            header_byte,
            capacity,
            ..
        } = op
        {
            check_string_header(io, db, *field, *header_byte, *capacity)
                .map_err(preconditions_changed)?;
        }
    }
    verify(VerificationPoint::BeforeWrites, io).map_err(|detail| {
        preconditions_changed(FeedbackProblem::HeldCycle {
            point: VerificationPoint::BeforeWrites,
            detail,
        })
    })?;
    for (index, op) in writes.iter().enumerate() {
        send_one(io, db, op).map_err(|(observation, problem)| {
            (if index == 0 { observation } else { WriteObservation::OutcomeUnknown }, problem)
        })?;
        // Finish is a notification: the PLC may consume and clear it as soon
        // as the S7 write is acknowledged. All other writes still need readback.
        if !matches!(op, S7Write::Bit { field: Field::Finish, value: true, .. }) {
            read_back(io, db, op).map_err(|problem| (WriteObservation::OutcomeUnknown, problem))?;
        }
    }
    verify(VerificationPoint::AfterReadback, io).map_err(|detail| {
        (WriteObservation::OutcomeUnknown, FeedbackProblem::HeldCycle {
            point: VerificationPoint::AfterReadback,
            detail,
        })
    })
}

fn check_string_header(
    io: &mut impl PlcTransport,
    db: u16,
    field: Field,
    byte: u32,
    capacity: u8,
) -> Result<(), FeedbackProblem> {
    let header = io
        .read_bytes(db, byte, 2)
        .map_err(|detail| FeedbackProblem::StringHeader { field, detail })?;
    if !matches!(header.as_slice(), [max, len] if *max == capacity && len <= max) {
        return Err(FeedbackProblem::StringHeader {
            field,
            detail: "PLC STRING 容量或长度与冻结布局不符".into(),
        });
    }
    Ok(())
}

fn send_one(io: &mut impl PlcTransport, db: u16, op: &S7Write) -> Result<(), WriteFailure> {
    let field = op_field(op);
    let effect = match op {
        S7Write::Bit {
            byte, bit, value, ..
        } => io.write_bit_confirmed(db, *byte, *bit, *value),
        S7Write::Int16 {
            byte, big_endian, ..
        } => io.write_bytes_confirmed(db, *byte, big_endian),
        S7Write::Real32 {
            byte, big_endian, ..
        } => io.write_bytes_confirmed(db, *byte, big_endian),
        S7Write::String {
            header_byte,
            capacity,
            length_and_body,
            ..
        } => {
            check_string_header(io, db, field, *header_byte, *capacity)
                .map_err(preconditions_changed)?;
            io.write_bytes_confirmed(db, header_byte + 1, length_and_body)
        }
    };
    effect.map_err(|error| {
        let (observation, detail) = match error {
            PlcWriteError::Refused(detail) => (
                WriteObservation::ProvenUnsent(RefusalReason::TransportProvenUnsent), detail,
            ),
            PlcWriteError::Uncertain(detail) => (WriteObservation::OutcomeUnknown, detail),
        };
        (observation, FeedbackProblem::Write { field, detail })
    })
}

fn read_back(io: &mut impl PlcTransport, db: u16, op: &S7Write) -> Result<(), FeedbackProblem> {
    let field = op_field(op);
    let mut read = |start, len| {
        io.read_bytes(db, start, len)
            .map_err(|detail| FeedbackProblem::Readback { field, detail })
    };
    let matches = match op {
        S7Write::Bit {
            byte, bit, value, ..
        } => {
            matches!(read(*byte, 1)?.as_slice(), [actual] if (actual & (1 << bit) != 0) == *value)
        }
        S7Write::Int16 {
            byte, big_endian, ..
        } => read(*byte, 2)?.as_slice() == big_endian,
        S7Write::Real32 {
            byte, big_endian, ..
        } => read(*byte, 4)?.as_slice() == big_endian,
        S7Write::String {
            header_byte,
            capacity,
            length_and_body,
            ..
        } => {
            let actual = read(*header_byte, 1 + length_and_body.len())?;
            actual.split_first() == Some((capacity, length_and_body.as_slice()))
        }
    };
    if !matches {
        return Err(FeedbackProblem::Readback {
            field,
            detail: "PLC 实际读回与冻结写入数据不符".into(),
        });
    }
    Ok(())
}

fn op_field(op: &S7Write) -> Field {
    match op {
        S7Write::Bit { field, .. }
        | S7Write::Int16 { field, .. }
        | S7Write::Real32 { field, .. }
        | S7Write::String { field, .. } => *field,
    }
}

fn check_writes(
    endpoint: PlcEndpoint,
    kind: EffectKind,
    writes: &[S7Write],
) -> Result<(), FeedbackError> {
    if writes.len() > MAX_WRITES || !valid_sequence(kind, writes) {
        return Err(FeedbackError::InvalidWrites);
    }
    let mut spans = Vec::with_capacity(writes.len());
    for op in writes {
        let (db, byte, bit, width) = match op {
            S7Write::Bit { db, byte, bit, .. } if *bit < 8 => (*db, *byte, u64::from(*bit), 1),
            S7Write::Int16 { db, byte, .. } => (*db, *byte, 0, 16),
            S7Write::Real32 {
                db,
                byte,
                big_endian,
                ..
            } if f32::from_be_bytes(*big_endian).is_finite() => (*db, *byte, 0, 32),
            S7Write::String {
                db,
                header_byte,
                capacity,
                length_and_body,
                ..
            } if valid_string(*capacity, length_and_body) => {
                (*db, *header_byte, 0, (u64::from(*capacity) + 2) * 8)
            }
            _ => return Err(FeedbackError::InvalidWrites),
        };
        let start = u64::from(byte) * 8 + bit;
        let end = start + width;
        if db != endpoint.db
            || end > (u64::from(MAX_DB_BYTE) + 1) * 8
            || spans
                .iter()
                .any(|&(old_start, old_end)| start < old_end && old_start < end)
        {
            return Err(FeedbackError::InvalidWrites);
        }
        spans.push((start, end));
    }
    Ok(())
}

fn valid_string(capacity: u8, value: &[u8]) -> bool {
    matches!(value.split_first(), Some((&len, bytes)) if (1..=254).contains(&capacity)
        && len <= capacity && usize::from(len) == bytes.len() && bytes.is_ascii() && !bytes.contains(&0))
}

fn valid_sequence(kind: EffectKind, writes: &[S7Write]) -> bool {
    if kind == EffectKind::Reset {
        return matches!(
            writes,
            [
                S7Write::Bit {
                    field: Field::Testing,
                    value: true,
                    ..
                },
                S7Write::Bit {
                    field: Field::Start,
                    value: false,
                    ..
                },
            ]
        );
    }
    let [S7Write::Int16 {
        field: Field::Error,
        ..
    }
    | S7Write::String {
        field: Field::Error,
        ..
    }, middle @ .., S7Write::Bit {
        field: Field::Finish,
        value: true,
        ..
    }, S7Write::Bit {
        field: Field::Testing,
        value: false,
        ..
    }] = writes
    else {
        return false;
    };
    let middle = match middle {
        [S7Write::String {
            field: Field::OutputSn,
            ..
        }, rest @ ..] => rest,
        rest => rest,
    };
    let [S7Write::Bit {
        field: Field::Result,
        ..
    }, metrics @ ..] = middle
    else {
        return false;
    };
    let supported = [
        Field::Score,
        Field::Spl,
        Field::Loudness,
        Field::Vibration,
        Field::AiScore,
    ];
    let mut remaining = supported.as_slice();
    for metric in metrics {
        let S7Write::Real32 { field, .. } = metric else {
            return false;
        };
        let Some(index) = remaining.iter().position(|candidate| candidate == field) else {
            return false;
        };
        remaining = &remaining[index + 1..];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::plc_trigger::TriggerId;
    use jingchen_backend::qpc_alignment::TriggerQpc;

    const RUN: &str = "b319cbd8-29a0-485b-a184-8d1831eab308";
    const SOURCE: [u8; 32] = [19; 32];

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Read(u16, u32, usize),
        Bytes(u16, u32, Vec<u8>),
        Bit(u16, u32, u8, bool),
    }

    struct FakeTransport {
        calls: Vec<Call>,
        memory: [u8; 64],
        lose_bit_ack: Option<u8>,
        clear_bit_on_ack: Option<u8>,
        refuse_bit: Option<u8>,
        wrong_readback: Option<u32>,
    }

    impl FakeTransport {
        fn new() -> Self {
            let mut memory = [0; 64];
            memory[0] = 0b1000_1001;
            memory[4] = 10;
            memory[8] = b'Z';
            Self {
                calls: Vec::new(),
                memory,
                lose_bit_ack: None,
                clear_bit_on_ack: None,
                refuse_bit: None,
                wrong_readback: None,
            }
        }

        fn writes(&self) -> Vec<&Call> {
            self.calls
                .iter()
                .filter(|call| !matches!(call, Call::Read(..)))
                .collect()
        }
    }

    impl PlcTransport for FakeTransport {
        fn read_bytes(&mut self, db: u16, address: u32, len: usize) -> Result<Vec<u8>, String> {
            self.calls.push(Call::Read(db, address, len));
            let mut bytes = self.memory[address as usize..address as usize + len].to_vec();
            if self.wrong_readback == Some(address) {
                bytes[0] ^= 1;
            }
            Ok(bytes)
        }

        fn write_bytes(&mut self, db: u16, address: u32, bytes: &[u8]) -> Result<(), String> {
            self.calls.push(Call::Bytes(db, address, bytes.to_vec()));
            self.memory[address as usize..address as usize + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }

        fn write_bit(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> Result<(), String> {
            self.calls.push(Call::Bit(db, byte, bit, value));
            let mask = 1 << bit;
            let target = &mut self.memory[byte as usize];
            *target = (*target & !mask) | if value { mask } else { 0 };
            if self.clear_bit_on_ack == Some(bit) {
                *target &= !mask;
            }
            if self.lose_bit_ack == Some(bit) {
                return Err("mock lost acknowledgement".into());
            }
            Ok(())
        }

        fn write_bit_confirmed(&mut self, db: u16, byte: u32, bit: u8, value: bool) -> Result<(), crate::plc_transport::PlcWriteError> {
            use crate::plc_transport::PlcWriteError;
            if self.refuse_bit == Some(bit) {
                return Err(PlcWriteError::Refused("mock refusal with nothing sent".into()));
            }
            self.write_bit(db, byte, bit, value).map_err(PlcWriteError::Uncertain)
        }
    }

    fn bit(field: Field, bit: u8, value: bool) -> S7Write {
        S7Write::Bit {
            field,
            db: 1,
            byte: 0,
            bit,
            value,
        }
    }

    fn reset() -> Vec<S7Write> {
        vec![bit(Field::Testing, 3, true), bit(Field::Start, 0, false)]
    }

    fn completion() -> Vec<S7Write> {
        vec![
            S7Write::Int16 {
                field: Field::Error,
                db: 1,
                byte: 2,
                big_endian: [0, 0],
            },
            S7Write::String {
                field: Field::OutputSn,
                db: 1,
                header_byte: 4,
                capacity: 10,
                length_and_body: vec![2, b'S', b'N'],
            },
            bit(Field::Result, 1, true),
            S7Write::Real32 {
                field: Field::Score,
                db: 1,
                byte: 16,
                big_endian: 31.25f32.to_be_bytes(),
            },
            bit(Field::Finish, 2, true),
            bit(Field::Testing, 3, false),
        ]
    }

    fn witness(kind: EffectKind, regenerated_writes: &[S7Write]) -> FeedbackWitness<'_> {
        FeedbackWitness {
            endpoint: PlcEndpoint {
                plc_id: 1,
                endpoint: "127.0.0.1:102".parse().unwrap(),
                rack: 0,
                slot: 1,
                db: 1,
            },
            kind,
            run_id: RUN,
            trigger: DetectedTrigger {
                id: TriggerId {
                    generation: 3,
                    sequence: 4,
                },
                audio_generation: NonZeroU64::new(5),
                observed: TriggerQpc::new(70, 1000).unwrap(),
            },
            protocol_revision: NonZeroU64::new(1).unwrap(),
            source_evidence_sha256: SOURCE,
            layout_sha256: fingerprint_layout(b"exact frozen layout").unwrap(),
            regenerated_writes,
        }
    }

    fn intent(witness: &FeedbackWitness<'_>) -> PlcEffectIntent {
        let fingerprints = feedback_fingerprints(
            witness.endpoint,
            witness.kind,
            witness.layout_sha256,
            witness.regenerated_writes,
        )
        .unwrap();
        PlcEffectIntent {
            endpoint: witness.endpoint,
            kind: witness.kind,
            run_id: witness.run_id.to_string(),
            trigger: witness.trigger,
            protocol_revision: witness.protocol_revision,
            source_evidence_sha256: witness.source_evidence_sha256,
            request_sha256: fingerprints.request_sha256,
            expected_readback_sha256: fingerprints.expected_readback_sha256,
            request_payload: fingerprints.request_payload,
        }
    }

    #[test]
    fn ordered_completion_has_exact_field_readback_and_preserves_string_capacity_and_other_bits() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut io = FakeTransport::new();
        let writes = completion();
        let witness = witness(EffectKind::ResultCommit, &writes);
        let mut verification_points = Vec::new();
        let expected = intent(&witness).expected_readback_sha256;
        let status = execute_feedback(
            &mut journal,
            &mut io,
            intent(&witness),
            &writes,
            &witness,
            |point, io| {
                if point == VerificationPoint::BeforeWrites {
                    assert!(io.writes().is_empty());
                } else {
                    assert_eq!(io.calls.last(), Some(&Call::Read(1, 0, 1)));
                }
                verification_points.push(point);
                Ok(())
            },
        )
        .unwrap();
        assert!(
            matches!(status, FeedbackOutcome::Attempted { status, problem: None }
            if status.observation == WriteObservation::ConfirmedReadback(expected))
        );
        assert_eq!(
            verification_points,
            [
                VerificationPoint::BeforeWrites,
                VerificationPoint::AfterReadback
            ]
        );
        assert_eq!(
            io.writes(),
            [
                &Call::Bytes(1, 2, vec![0, 0]),
                &Call::Bytes(1, 5, vec![2, b'S', b'N']),
                &Call::Bit(1, 0, 1, true),
                &Call::Bytes(1, 16, 31.25f32.to_be_bytes().to_vec()),
                &Call::Bit(1, 0, 2, true),
                &Call::Bit(1, 0, 3, false),
            ]
        );
        assert_eq!(&io.memory[4..9], &[10, 2, b'S', b'N', b'Z']);
        assert_eq!(io.memory[0], 0b1000_0111);
        assert!(io.calls.contains(&Call::Read(1, 4, 4)));
    }

    #[test]
    fn failed_before_writes_records_proven_unsent_without_unresolved_attempt() {
        use crate::develop_plc_effects::RefusalReason;

        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut io = FakeTransport::new();
        let writes = reset();
        let witness = witness(EffectKind::Reset, &writes);
        let result = execute_feedback(&mut journal, &mut io, intent(&witness), &writes, &witness, |point, _| {
            assert_eq!(point, VerificationPoint::BeforeWrites);
            Err("mock cycle changed".into())
        }).unwrap();
        assert!(matches!(result, FeedbackOutcome::Attempted {
            status: AttemptStatus { observation: WriteObservation::ProvenUnsent(RefusalReason::PreconditionsChanged), .. },
            problem: Some(FeedbackProblem::HeldCycle { point: VerificationPoint::BeforeWrites, .. }),
        }), "{result:?}");
        assert!(io.writes().is_empty());
        assert_eq!(journal.inspect_unresolved(witness.endpoint).unwrap(), None);
    }

    #[test]
    fn refusal_only_proves_unsent_if_no_prior_write_was_sent() {
        use crate::develop_plc_effects::RefusalReason;

        for (bit, field, expected, unresolved) in [
            (3, Field::Testing, WriteObservation::ProvenUnsent(RefusalReason::TransportProvenUnsent), false),
            (0, Field::Start, WriteObservation::OutcomeUnknown, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
            let mut io = FakeTransport::new();
            io.refuse_bit = Some(bit);
            let writes = reset();
            let witness = witness(EffectKind::Reset, &writes);
            let result = execute_feedback(&mut journal, &mut io, intent(&witness), &writes, &witness, |_, _| Ok(())).unwrap();
            assert!(matches!(result, FeedbackOutcome::Attempted {
                status, problem: Some(FeedbackProblem::Write { field: refused, .. })
            } if status.observation == expected && refused == field), "{result:?}");
            assert_eq!(io.writes().len(), usize::from(unresolved));
            assert_eq!(journal.inspect_unresolved(witness.endpoint).unwrap().is_some(), unresolved);
        }
    }

    #[test]
    fn changed_string_header_before_first_write_is_proven_unsent() {
        use crate::develop_plc_effects::RefusalReason;

        let mut writes = completion();
        writes[0] = S7Write::String { field: Field::Error, db: 1, header_byte: 24,
            capacity: 5, length_and_body: vec![1, b'0'] };
        let witness = witness(EffectKind::ResultCommit, &writes);
        for initially_valid in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
            let mut io = FakeTransport::new();
            io.memory[24] = if initially_valid { 5 } else { 6 };
            let result = execute_feedback(&mut journal, &mut io, intent(&witness), &writes, &witness, |point, io| {
                assert!(initially_valid);
                assert_eq!(point, VerificationPoint::BeforeWrites);
                io.memory[24] = 6;
                Ok(())
            }).unwrap();
            assert!(matches!(result, FeedbackOutcome::Attempted {
                status: AttemptStatus { observation: WriteObservation::ProvenUnsent(RefusalReason::PreconditionsChanged), .. },
                problem: Some(FeedbackProblem::StringHeader { field: Field::Error, .. }),
            }), "{result:?}");
            assert!(io.writes().is_empty());
            assert_eq!(journal.inspect_unresolved(witness.endpoint).unwrap(), None);
        }
    }

    #[test]
    fn finish_cleared_on_ack_does_not_prevent_confirming_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut io = FakeTransport::new();
        io.clear_bit_on_ack = Some(2);
        let writes = completion();
        let witness = witness(EffectKind::ResultCommit, &writes);
        let expected = intent(&witness).expected_readback_sha256;
        let result = execute_feedback(&mut journal, &mut io, intent(&witness), &writes, &witness, |point, io| {
            if point == VerificationPoint::AfterReadback {
                assert_eq!(io.calls.last(), Some(&Call::Read(1, 0, 1)));
                assert_eq!(io.memory[0] & 0b1100, 0, "Finish and Testing must both be low");
            }
            Ok(())
        }).unwrap();
        assert!(matches!(result, FeedbackOutcome::Attempted { status, problem: None }
            if status.observation == WriteObservation::ConfirmedReadback(expected)), "{result:?}");
        assert_eq!(journal.inspect_unresolved(witness.endpoint).unwrap(), None);
    }

    #[test]
    fn losing_second_reset_ack_leaves_unknown_and_reopening_never_resends() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut io = FakeTransport::new();
        io.lose_bit_ack = Some(0);
        let writes = reset();
        let witness = witness(EffectKind::Reset, &writes);
        let result = execute_feedback(
            &mut journal,
            &mut io,
            intent(&witness),
            &writes,
            &witness,
            |_, _| Ok(()),
        )
        .unwrap();
        let FeedbackOutcome::Attempted {
            status,
            problem:
                Some(FeedbackProblem::Write {
                    field: Field::Start,
                    ..
                }),
        } = result
        else {
            panic!("expected unknown: {result:?}");
        };
        assert_eq!(status.observation, WriteObservation::OutcomeUnknown);
        assert_eq!(
            io.writes(),
            [&Call::Bit(1, 0, 3, true), &Call::Bit(1, 0, 0, false)]
        );
        let calls = io.calls.len();
        drop(journal);
        let mut journal = PlcEffectJournal::open(dir.path()).unwrap();
        let pending = journal
            .inspect_unresolved(witness.endpoint)
            .unwrap()
            .unwrap();
        let action: serde_json::Value = serde_json::from_str(&pending.intent_json).unwrap();
        assert_eq!(
            action["request_payload"].as_str().unwrap().as_bytes(),
            intent(&witness).request_payload
        );
        let duplicate = execute_feedback(
            &mut journal,
            &mut io,
            intent(&witness),
            &writes,
            &witness,
            |_, _| panic!("duplicate invoked verification"),
        )
        .unwrap();
        assert!(matches!(duplicate, FeedbackOutcome::Existing(existing) if existing == status));
        assert_eq!(io.calls.len(), calls);
    }

    #[test]
    fn destination_and_layout_mismatches_do_not_claim_or_call_transport() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
        let mut io = FakeTransport::new();
        let writes = reset();
        let valid_witness = witness(EffectKind::Reset, &writes);
        let mut wrong_destination = witness(EffectKind::Reset, &writes);
        wrong_destination.endpoint.db = 2;
        let mut wrong_layout = witness(EffectKind::Reset, &writes);
        wrong_layout.layout_sha256[0] ^= 1;
        let mut wrong_source = witness(EffectKind::Reset, &writes);
        wrong_source.source_evidence_sha256[0] ^= 1;
        for invalid in [wrong_destination, wrong_layout, wrong_source] {
            let sent = execute_feedback(
                &mut journal,
                &mut io,
                intent(&valid_witness),
                &writes,
                &invalid,
                |_, _| panic!("mismatch invoked verification"),
            );
            assert!(matches!(sent, Err(FeedbackError::WitnessMismatch)));
        }
        let mut wrong_db = writes.clone();
        let S7Write::Bit { db, .. } = &mut wrong_db[0] else {
            unreachable!()
        };
        *db = 2;
        let regenerated_with_wrong_db = witness(EffectKind::Reset, &wrong_db);
        let sent = execute_feedback(
            &mut journal,
            &mut io,
            intent(&valid_witness),
            &wrong_db,
            &regenerated_with_wrong_db,
            |_, _| panic!("wrong DB invoked verification"),
        );
        assert!(matches!(sent, Err(FeedbackError::InvalidWrites)));
        for rehash in [false, true] {
            let mut wrong_payload = intent(&valid_witness);
            // Equivalent JSON, different canonical request bytes.
            wrong_payload.request_payload.push(b' ');
            if rehash {
                wrong_payload.request_sha256 =
                    feedback_request_sha256(&wrong_payload.request_payload);
            }
            let sent = execute_feedback(
                &mut journal,
                &mut io,
                wrong_payload,
                &writes,
                &valid_witness,
                |_, _| panic!("wrong payload invoked verification"),
            );
            assert!(matches!(sent, Err(FeedbackError::WitnessMismatch)));
        }
        assert!(io.calls.is_empty());
        assert_eq!(journal.inspect(&intent(&valid_witness)).unwrap(), None);
    }

    #[test]
    fn changed_held_cycle_or_wrong_readback_never_confirms() {
        let writes = completion();
        let witness = witness(EffectKind::ResultCommit, &writes);
        for changed_cycle in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut journal = PlcEffectJournal::initialize(dir.path()).unwrap();
            let mut io = FakeTransport::new();
            if !changed_cycle {
                io.wrong_readback = Some(16);
            }
            let outcome = execute_feedback(
                &mut journal,
                &mut io,
                intent(&witness),
                &writes,
                &witness,
                |point, _| {
                    if point == VerificationPoint::AfterReadback {
                        Err("mock cycle changed".into())
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap();
            let FeedbackOutcome::Attempted {
                status,
                problem: Some(problem),
            } = outcome
            else {
                panic!("expected an uncertain attempt: {outcome:?}");
            };
            assert_eq!(status.observation, WriteObservation::OutcomeUnknown);
            if changed_cycle {
                assert!(matches!(
                    problem,
                    FeedbackProblem::HeldCycle {
                        point: VerificationPoint::AfterReadback,
                        ..
                    }
                ));
            } else {
                assert!(matches!(
                    problem,
                    FeedbackProblem::Readback {
                        field: Field::Score,
                        ..
                    }
                ));
                assert!(!io.writes().contains(&&Call::Bit(1, 0, 2, true)));
            }
        }
    }
}
