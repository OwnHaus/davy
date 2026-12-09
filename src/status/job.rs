//! A status change an agent asked for over MCP, as the writer applies it.
//! The CLI writes its changes in its own transaction (see `cli`); a call
//! of `/mcp` hands its change to the writer, which applies it with the
//! call's ledger row, so a change never lands without its row.

use super::store::{self, NewNotice, NewUpdate, Preview};
use crate::{access::Publisher, ledger::Who, tokens};
use anyhow::Result;
use rusqlite::Connection;
use std::sync::{Arc, OnceLock};

/// One status change by `who` at `at`. The writer leaves what the change
/// gave in `reply`, as a job returns only whether it was done.
pub struct Job {
    pub who: Who,
    pub at: i64,
    pub change: Change,
    pub reply: Arc<OnceLock<Applied>>,
}

/// What a change gave: the preview a draft or a publish left, none for a
/// discard, or the refusal. A refusal here tells the caller the change
/// was refused, where the writer's own error may also be a database that
/// failed: the transaction can still roll back after a change was done,
/// and then `reply` holds what the change gave and the writer the error.
pub type Applied = std::result::Result<Option<Preview>, String>;

pub enum Change {
    Notice(NewNotice),
    Update(NewUpdate),
    /// Publishes draft `draft` when its preview still has `digest`. An
    /// agent token's publish carries the proof of its unlock, which the
    /// writer reads again: a person may lock or revoke the token while
    /// the call waits for the writer.
    Publish {
        draft: i64,
        digest: String,
        proof: Option<Publisher>,
    },
    Discard {
        draft: i64,
    },
}

/// The refusal of a token's publish that carries no proof. The MCP side
/// adds the proof to every publish it admits, so only a bug gets here.
pub const NO_PROOF: &str = "only a token a person unlocked for publishing publishes";

/// Applies `job` in the writer's transaction. The inner error is a
/// refusal, and the store took back what the change wrote.
pub fn apply(c: &Connection, job: &Job) -> Result<Result<(), String>> {
    let result: Applied = match &job.change {
        Change::Notice(n) => store::draft_notice(c, &job.who, job.at, n)?.map(Some),
        Change::Update(u) => store::draft_update(c, &job.who, job.at, u)?.map(Some),
        Change::Publish {
            draft,
            digest,
            proof,
        } => match publish_refusal(c, &job.who, *proof)? {
            Some(why) => Err(why),
            None => store::publish(c, &job.who, job.at, *draft, digest, false)?.map(Some),
        },
        Change::Discard { draft } => store::discard(c, &job.who, *draft)?.map(|()| None),
    };
    let done = result.as_ref().map(drop).map_err(Clone::clone);
    drop(job.reply.set(result));
    Ok(done)
}

/// Why a publish by `who` is refused before the store reads the draft: a
/// token without the proof, or whose unlock is gone. The admin token is
/// refused by the store, and people need no unlock.
fn publish_refusal(c: &Connection, who: &Who, proof: Option<Publisher>) -> Result<Option<String>> {
    match (who, proof) {
        (Who::Token(_), Some(proof)) => tokens::publish_refusal(c, proof),
        (Who::Token(_), None) => Ok(Some(NO_PROOF.to_owned())),
        _ => Ok(None),
    }
}
