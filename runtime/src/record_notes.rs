//! One write tool. The approved action supplies the entire target request.

use async_trait::async_trait;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Client, Url, header::CONTENT_TYPE, redirect::Policy};
use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::{
    config::NoteToolConfig,
    domain::{
        ActionIntent, Job,
        approval::hex,
        note::{JOB_TYPE, NoteReceipt, RecordNote, SCOPE},
    },
    engine::{Connector, ConnectorError, ConnectorOutcome},
};

const ISSUER: &str = "railgate-note-authority";
const AUDIENCE: &str = "railgate-record-notes";
const ROLE: &str = "railgate_note_writer";
const MAX_RECEIPT_BYTES: usize = 4_096;

pub struct RecordNotes {
    client: Client,
    rpc: Url,
    origin: String,
    signing_key: EncodingKey,
}

#[derive(Serialize)]
struct DispatchGrant<'a> {
    iss: &'static str,
    aud: &'static str,
    role: &'static str,
    scope: &'static str,
    sub: &'a str,
    tenant: &'a str,
    customer: &'a str,
    job_id: uuid::Uuid,
    action_id: &'a str,
    payload_hash: String,
    note_id: uuid::Uuid,
    record_id: uuid::Uuid,
    text_hash: String,
    iat: i64,
    exp: i64,
}

impl RecordNotes {
    pub fn new(config: &NoteToolConfig) -> Result<Self, &'static str> {
        let rpc = Url::parse(&format!("{}/rpc/create_review_note", config.origin))
            .map_err(|_| "invalid note tool origin")?;
        let signing_key = EncodingKey::from_rsa_pem(config.signing_key.expose().as_bytes())
            .map_err(|_| "invalid note tool RSA signing key")?;
        // Exercise the accepted key at startup so a PEM with an unusable key
        // cannot defer its first signing failure until after consumption.
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &(), &signing_key)
            .map_err(|_| "invalid note tool RSA signing key")?;
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|_| "could not build the note tool client")?;
        Ok(Self {
            client,
            rpc,
            origin: config.origin.clone(),
            signing_key,
        })
    }

    fn grant<'a>(
        &self,
        job: &'a Job,
        action: &'a ActionIntent,
        note: &RecordNote,
        now: OffsetDateTime,
    ) -> Result<DispatchGrant<'a>, ConnectorError> {
        let identity = job
            .subject
            .as_deref()
            .zip(job.customer_id.as_deref());
        let Some((subject, customer)) = identity else {
            return Err(denied("note tool requires a requester and customer"));
        };
        if job.job_type != JOB_TYPE
            || action.tool_name != JOB_TYPE
            || action.job_id != job.id
            || action.step_id != "job"
            || action.action_index != 0
            || action.target.as_deref() != Some(self.origin.as_str())
            || action.scopes.as_slice() != [SCOPE]
            || !job
                .admitted_scopes
                .as_ref()
                .is_some_and(|scopes| {
                    scopes
                        .iter()
                        .any(|scope| scope == SCOPE)
                })
            || !action.verify_hash()
        {
            return Err(denied(
                "note tool requires the exact approved action and admission grant",
            ));
        }
        Ok(DispatchGrant {
            iss: ISSUER,
            aud: AUDIENCE,
            role: ROLE,
            scope: SCOPE,
            sub: subject,
            tenant: &job.tenant_id,
            customer,
            job_id: job.id,
            action_id: action.id.as_str(),
            payload_hash: hex(&action.payload_hash),
            note_id: note.note_id,
            record_id: note.record_id,
            text_hash: note.text_hash(),
            iat: now.unix_timestamp(),
            exp: (now + Duration::seconds(30)).unix_timestamp(),
        })
    }
}

#[async_trait]
impl Connector for RecordNotes {
    async fn run(&self, _job: &Job) -> Result<ConnectorOutcome, ConnectorError> {
        Err(denied("note tool requires an approved action"))
    }

    async fn run_approved(
        &self,
        job: &Job,
        action: &ActionIntent,
    ) -> Result<ConnectorOutcome, ConnectorError> {
        let note =
            RecordNote::parse(&action.arguments).ok_or_else(|| denied("invalid record note"))?;
        let grant = self.grant(job, action, &note, OffsetDateTime::now_utc())?;
        let token = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &grant, &self.signing_key)
            .map_err(|_| denied("could not sign the record note grant"))?;
        let response = self
            .client
            .post(self.rpc.clone())
            .bearer_auth(token)
            .json(&note)
            .send()
            .await
            .map_err(|_| unknown_receipt())?;
        match response.status().as_u16() {
            200 => {}
            // The owned RPC uses these statuses for a rejected transaction.
            400 | 401 | 403 | 404 | 409 | 422 => {
                return Err(denied("the note target refused the action"));
            }
            _ => return Err(unknown_receipt()),
        }
        if !response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
        {
            return Err(unknown_receipt());
        }
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| unknown_receipt())?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_RECEIPT_BYTES {
                return Err(unknown_receipt());
            }
            bytes.extend_from_slice(&chunk);
        }
        let receipt: NoteReceipt = serde_json::from_slice(&bytes).map_err(|_| unknown_receipt())?;
        if !receipt.matches(action, grant.tenant, grant.customer, grant.sub) {
            return Err(unknown_receipt());
        }
        Ok(ConnectorOutcome::ConfirmedNote(receipt))
    }
}

fn denied(reason: &str) -> ConnectorError {
    ConnectorError::Failed(reason.to_owned())
}

fn unknown_receipt() -> ConnectorError {
    ConnectorError::Transient("the record note receipt was not confirmed".to_owned())
}
