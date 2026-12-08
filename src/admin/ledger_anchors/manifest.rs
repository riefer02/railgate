use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    time::Duration as StdDuration,
};

use hmac::{Hmac, KeyInit as _, Mac as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{config::SecretString, ledger::RunKey};

use super::{AnchorError, parse_day};

const SIGNATURE_DOMAIN: &[u8] = b"railgate/ledger-manifest/v1\0";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchor {
    pub run: RunKey,
    pub day: String,
    pub head_seq: i64,
    pub head_hash: String,
    pub row_count: i64,
    pub created_at: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RetentionPolicy {
    pub seconds: i64,
    pub tenant_override: bool,
    pub updated_at: String,
    pub last_call_at: String,
    pub evaluated_at: String,
}

impl RetentionPolicy {
    pub(super) fn permits_prune(&self) -> bool {
        if !(30 * 86_400..=36_500 * 86_400).contains(&self.seconds) {
            return false;
        }
        let timestamps = (
            OffsetDateTime::parse(&self.updated_at, &Rfc3339),
            OffsetDateTime::parse(&self.last_call_at, &Rfc3339),
            OffsetDateTime::parse(&self.evaluated_at, &Rfc3339),
        );
        matches!(timestamps, (Ok(updated), Ok(last_call), Ok(evaluated))
            if evaluated - updated.max(last_call) > Duration::seconds(self.seconds))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PruneReason {
    RetentionExpired,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Record {
    Anchor {
        anchor: Anchor,
        row_hashes: Vec<String>,
    },
    Pruned {
        anchor: Anchor,
        reason: PruneReason,
        policy: RetentionPolicy,
    },
    PruneCommitted {
        run: RunKey,
        intent_hash: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    previous_hash: String,
    record: Record,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Line {
    payload: Payload,
    signature: String,
}

#[derive(Default)]
pub(super) struct History {
    pub anchors: BTreeMap<String, Anchor>,
    pub row_hashes: Vec<String>,
    last_day: String,
    pending: Option<(String, RetentionPolicy)>,
    pub pruned: Option<RetentionPolicy>,
}

impl History {
    pub fn latest(&self) -> Option<&Anchor> {
        self.anchors.get(&self.last_day)
    }
}

pub(super) struct Manifest {
    file: File,
    key: SecretString,
    pub runs: BTreeMap<RunKey, History>,
    pub tip: String,
    lines: usize,
}

pub(super) fn valid_hash(hash: &str) -> bool {
    let mut bytes = [0; 32];
    hex::decode_to_slice(hash, &mut bytes).is_ok()
}

impl Manifest {
    pub async fn open(
        path: PathBuf,
        key: SecretString,
        write: bool,
        required_tip: Option<String>,
    ) -> Result<Self, AnchorError> {
        let file = tokio::task::spawn_blocking(move || {
            let file = OpenOptions::new()
                .read(true)
                .append(write)
                .open(path)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("ledger manifest must be a regular file"));
            }
            Ok(file)
        })
        .await??;
        let lock_deadline = tokio::time::Instant::now() + StdDuration::from_secs(30);
        loop {
            let locked = if write {
                file.try_lock()
            } else {
                file.try_lock_shared()
            };
            match locked {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if tokio::time::Instant::now() < lock_deadline => {
                    tokio::time::sleep(StdDuration::from_millis(25)).await;
                }
                Err(TryLockError::WouldBlock) => return Err(AnchorError::ManifestBusy),
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        tokio::task::spawn_blocking(move || Self::read(file, key, write, required_tip)).await?
    }

    fn read(
        file: File,
        key: SecretString,
        write: bool,
        required_tip: Option<String>,
    ) -> Result<Self, AnchorError> {
        if write {
            // A previous process may have finished writing a line before its
            // sync failed. Make that line durable before adopting it on retry.
            file.sync_all()?;
        }

        let mut reader = BufReader::new(file.try_clone()?);
        let mut manifest = Self {
            file,
            key,
            runs: BTreeMap::new(),
            tip: hex::encode(crate::ledger::GENESIS_HASH),
            lines: 0,
        };
        let mut seen_tip = required_tip
            .as_ref()
            .is_none_or(|tip| *tip == manifest.tip);
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes)? != 0 {
            manifest.lines += 1;
            manifest.read_line(&bytes)?;
            seen_tip |= required_tip.as_ref() == Some(&manifest.tip);
            bytes.clear();
        }
        if !seen_tip {
            return Err(AnchorError::Broken {
                line: None,
                reason: "the trusted manifest tip is absent",
            });
        }
        Ok(manifest)
    }

    fn read_line(&mut self, bytes: &[u8]) -> Result<(), AnchorError> {
        let bad_line = |reason| AnchorError::Broken {
            line: Some(self.lines),
            reason,
        };
        let line: Line = serde_json::from_slice(bytes).map_err(|_| bad_line("invalid JSON"))?;
        if encode_line(&line)? != bytes {
            return Err(bad_line("line encoding or newline differs"));
        }
        if line.payload.previous_hash != self.tip {
            return Err(bad_line("previous line hash differs"));
        }
        let expected = sign(&self.key, &line.payload)?;
        if !bool::from(
            expected
                .as_bytes()
                .ct_eq(line.signature.as_bytes()),
        ) {
            return Err(bad_line("signature differs"));
        }
        self.tip = hex::encode(Sha256::digest(bytes));
        apply_record(&mut self.runs, line.payload.record, &self.tip).map_err(bad_line)
    }

    /// Returns line hashes in append order. The file remains locked across the
    /// caller's database work, including the commit following a prune intent.
    pub async fn append(&mut self, records: Vec<Record>) -> Result<Vec<String>, AnchorError> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let mut file = self.file.try_clone()?;
        let mut tip = self.tip.clone();
        let key = self.key.clone();
        let mut runs = std::mem::take(&mut self.runs);
        let mut number = self.lines;
        let (runs, tip, number, hashes) = tokio::task::spawn_blocking(move || {
            let mut hashes = Vec::with_capacity(records.len());
            let mut lines = Vec::with_capacity(records.len());
            for record in records {
                let payload = Payload {
                    previous_hash: tip,
                    record,
                };
                let signature = sign(&key, &payload)?;
                let line = Line { payload, signature };
                let bytes = encode_line(&line)?;
                tip = hex::encode(Sha256::digest(&bytes));
                number += 1;
                apply_record(&mut runs, line.payload.record, &tip).map_err(|reason| {
                    AnchorError::Broken {
                        line: Some(number),
                        reason,
                    }
                })?;
                lines.push(bytes);
                hashes.push(tip.clone());
            }
            for bytes in lines {
                file.write_all(&bytes)?;
            }
            file.sync_all()?;
            Ok::<_, AnchorError>((runs, tip, number, hashes))
        })
        .await??;
        self.runs = runs;
        self.tip = tip;
        self.lines = number;
        Ok(hashes)
    }
}

fn apply_record(
    runs: &mut BTreeMap<RunKey, History>,
    record: Record,
    line_hash: &str,
) -> Result<(), &'static str> {
    match record {
        Record::Anchor { anchor, row_hashes } => {
            let history = runs
                .entry(anchor.run.clone())
                .or_default();
            let count = history
                .row_hashes
                .len()
                .saturating_add(row_hashes.len());
            let head = row_hashes
                .last()
                .or_else(|| history.row_hashes.last());
            if history.pruned.is_some()
                || history
                    .anchors
                    .contains_key(&anchor.day)
                || parse_day(&anchor.day).is_err()
                || OffsetDateTime::parse(&anchor.created_at, &Rfc3339).is_err()
                || anchor.head_seq != anchor.row_count
                || usize::try_from(anchor.row_count) != Ok(count)
                || head != Some(&anchor.head_hash)
                || row_hashes
                    .iter()
                    .any(|hash| !valid_hash(hash))
            {
                return Err("invalid anchor coordinates or row hashes");
            }
            history.row_hashes.extend(row_hashes);
            history.last_day.clone_from(&anchor.day);
            history
                .anchors
                .insert(anchor.day.clone(), anchor);
            history.pending = None;
        }
        Record::Pruned {
            anchor,
            reason: PruneReason::RetentionExpired,
            policy,
        } => {
            let history = runs
                .get_mut(&anchor.run)
                .ok_or("prune has no anchor")?;
            if history.pruned.is_some()
                || history.latest() != Some(&anchor)
                || !policy.permits_prune()
            {
                return Err("prune does not match the last anchor or retention policy");
            }
            history.pending = Some((line_hash.to_owned(), policy));
        }
        Record::PruneCommitted { run, intent_hash } => {
            let history = runs
                .get_mut(&run)
                .ok_or("prune commit has no anchor")?;
            let (hash, policy) = history
                .pending
                .take()
                .ok_or("prune commit has no intent")?;
            if history.pruned.is_some() || intent_hash != hash {
                return Err("prune commit does not match the intent");
            }
            history.pruned = Some(policy);
        }
    }
    Ok(())
}

fn sign(key: &SecretString, payload: &Payload) -> Result<String, AnchorError> {
    let mut decoded = zeroize::Zeroizing::new([0; 32]);
    hex::decode_to_slice(key.expose(), decoded.as_mut()).map_err(|_| AnchorError::InvalidKey)?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(decoded.as_ref()).map_err(|_| AnchorError::InvalidKey)?;
    mac.update(SIGNATURE_DOMAIN);
    mac.update(&serde_json::to_vec(payload)?);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

fn encode_line(line: &Line) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    Ok(bytes)
}
