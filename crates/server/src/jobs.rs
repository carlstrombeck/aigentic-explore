//! The driver of a background job: once a person approves a `start_job`
//! proposal, it makes the job's own thread in the front thread's project,
//! seeds it with the brief, waits for it to end, and posts one
//! `job_finished` on the front thread saying what it did, what it cost
//! and whether it fell over.
//!
//! The driver writes no log itself: the child's events go through the
//! child's actor and the return through the front's, so each thread keeps
//! its single writer.

use std::sync::Arc;
use std::time::Duration;

use aigentic_api::{JobState, Notice, Response, ThreadState};
use aigentic_runtime::aigentic_core::{Author, ContentBlock, Event, EventKind, ProviderError};
use aigentic_runtime::aigentic_log::{
    AssistantMessagePayload, BatchReturnedPayload, DecisionAnswer, DecisionKind,
    JobFinishedPayload, JobOutcome, TurnEndedPayload, decision_records,
};
use aigentic_runtime::{INTERRUPTED, JobSpec, Mode};
use time::OffsetDateTime;
use tokio::sync::{mpsc, oneshot};
use ulid::Ulid;

use crate::actor::{Mail, Mailbox};
use crate::runs::Working;
use crate::threads::{ThreadError, ThreadTable};

/// How often the driver asks the child whether it has ended.
pub const JOB_TICK: Duration = Duration::from_millis(250);

/// How long a job may run before the driver stops it.
pub const JOB_DEADLINE: Duration = Duration::from_secs(6 * 60 * 60);

/// The most characters of the job's last words the return carries: one
/// screen on the front thread. The rest stays in the job's own thread.
pub const JOB_SUMMARY_CHARS: usize = 2_000;

/// What a person approved, as the front thread's actor hands it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approved {
    /// The person who said yes: the job's thread is theirs.
    pub by: Author,
    pub task: String,
    /// The job's first message.
    pub brief: String,
    pub read_only: bool,
    /// The front thread's mode at the moment of the answer.
    pub mode: Mode,
    /// The `start_jobs` batch this job is one of: the batch proposal's
    /// event id. `None` for a job started alone.
    pub batch: Option<Ulid>,
}

/// Run an approved job to its end and post its return on `front`. A job
/// that fails once its thread exists posts a failed return saying why; one
/// that fails before that, or whose return cannot be posted at all, leaves
/// a warning on stderr.
pub async fn start(threads: Arc<ThreadTable>, front: Ulid, approved: Approved) {
    if let Err(e) = run(&threads, front, approved).await {
        eprintln!("warn  job from thread {front}: {e}");
    }
}

async fn run(
    threads: &Arc<ThreadTable>,
    front: Ulid,
    approved: Approved,
) -> Result<(), ThreadError> {
    let project = threads
        .project_of(front)
        .ok_or(ThreadError::NoThread(front))?;
    let root = threads
        .root_of_thread(front)
        .ok_or(ThreadError::NoThread(front))?;
    let child =
        threads.create_job_in(front, &project, &root, approved.by.clone(), approved.batch)?;
    let working = threads.runs().working();
    let driven = Driven::queued(working.clone(), child);
    // The table never closes its semaphore, so the wait ends only with a
    // permit, held until this job's return is posted.
    let _slot = threads
        .job_slots()
        .acquire_owned()
        .await
        .expect("the job slots are never closed");
    driven.running();
    // Past the masthead, a failure is the front's to hear: the person
    // approved this job and is waiting on its return.
    let result = match refusal(threads, front, child) {
        Ok(Some(Refusal::Returned)) => Ok(()),
        Ok(Some(Refusal::Budget(payload))) => post_return(threads, front, child, payload).await,
        Ok(None) => run_job(threads, front, child, approved, working).await,
        Err(e) => Err(e),
    };
    if let Err(e) = &result {
        report_failure(threads, front, child, e).await;
    }
    result
}

/// Why a job that now holds a slot must not run.
enum Refusal {
    /// The front already holds its return: another daemon posted one
    /// while this one waited, so running it would answer twice.
    Returned,
    /// Today's spend has reached `[portfolio] daily_budget_usd`; the
    /// return to post says so.
    Budget(JobFinishedPayload),
}

/// The check a queued job passes once it holds a slot, read from the logs
/// at that moment rather than when it was approved.
fn refusal(
    threads: &ThreadTable,
    front: Ulid,
    child: Ulid,
) -> Result<Option<Refusal>, ThreadError> {
    if returned(&threads.events_from(front, 0)?, child) {
        return Ok(Some(Refusal::Returned));
    }
    let Some(limit) = threads.daily_budget() else {
        return Ok(None);
    };
    let spent = threads.spent_on(OffsetDateTime::now_utc().date());
    if spent < limit {
        return Ok(None);
    }
    Ok(Some(Refusal::Budget(JobFinishedPayload {
        job_thread: child,
        outcome: JobOutcome::Stopped,
        summary: format!(
            "The job never started: today's spend is ${spent:.2}, at or over the daily budget \
             of ${limit:.2} ([portfolio] daily_budget_usd). Propose it again tomorrow, or \
             raise the budget."
        ),
        cost_usd: 0.0,
    })))
}

/// Everything after the job's slot is held: open both threads, seed the
/// job, wait for its end and post its return.
async fn run_job(
    threads: &Arc<ThreadTable>,
    front: Ulid,
    child: Ulid,
    approved: Approved,
    working: Working,
) -> Result<(), ThreadError> {
    let spec = JobSpec {
        front,
        read_only: approved.read_only,
        mode: approved.mode,
    };
    // A batch's jobs are made at once, so each takes its thread's place
    // among the front's jobs, the order `inspect_job` numbers them in.
    let number = match approved.batch {
        Some(_) => threads.job_number_of(child, front) as u32,
        None => job_number(&threads.events_from(front, 0)?),
    };
    let (front_box, _) = threads.open(front).await?;
    let (mailbox, _) = match threads.open_job(child, spec).await {
        Ok(opened) => opened,
        Err(e) => {
            threads.close(front);
            return Err(e);
        }
    };
    let forwarding = forward(&mailbox, front_box.clone(), child, number, working).await;
    let ended = drive(threads, &mailbox, approved.brief).await;
    threads.close(child);
    if let Some(task) = forwarding {
        task.abort();
    }
    let stopped = match ended {
        Ok(stopped) => stopped,
        Err(e) => {
            threads.close(front);
            return Err(e);
        }
    };
    let events = threads.events_from(child, 0)?;
    let payload = job_return(child, &events, stopped);

    let posted = send(&front_box, |reply| Mail::JobFinished { payload, reply }).await;
    threads.close(front);
    match posted {
        Some(Response::Ok) => Ok(()),
        other => Err(ThreadError::Refused(format!(
            "the return was not posted: {other:?}"
        ))),
    }
}

/// Post a failed return for a job the driver could not run. The front's
/// actor drops it when it already holds this job's return, so a failure
/// in posting the real one never shows twice.
async fn report_failure(threads: &Arc<ThreadTable>, front: Ulid, child: Ulid, error: &ThreadError) {
    let payload = JobFinishedPayload {
        job_thread: child,
        outcome: JobOutcome::Failed,
        summary: format!(
            "The job could not be run: {}. Its thread {child} may hold nothing.",
            clipped(&error.to_string())
        ),
        cost_usd: 0.0,
    };
    if let Err(e) = post_return(threads, front, child, payload).await {
        eprintln!("warn  job {child}: its failure was not posted on {front}: {e}");
    }
}

/// Post `payload` as `child`'s return on `front`, opening the front for
/// the post when nothing holds it open.
async fn post_return(
    threads: &Arc<ThreadTable>,
    front: Ulid,
    child: Ulid,
    payload: JobFinishedPayload,
) -> Result<(), ThreadError> {
    let opened = match threads.mailbox(front) {
        Some(mailbox) => Some(mailbox),
        None => threads.open(front).await.ok().map(|(mailbox, _)| {
            threads.close(front);
            mailbox
        }),
    };
    let posted = match opened {
        Some(mailbox) => send(&mailbox, |reply| Mail::JobFinished { payload, reply }).await,
        None => None,
    };
    match posted {
        Some(Response::Ok) => Ok(()),
        other => Err(ThreadError::Refused(format!(
            "job {child}'s return was not posted: {other:?}"
        ))),
    }
}

/// Seed the child with the brief and wait for it to go idle. The deadline
/// when it passed and the driver stopped the job, else `None`.
async fn drive(
    threads: &ThreadTable,
    mailbox: &Mailbox,
    brief: String,
) -> Result<Option<Duration>, ThreadError> {
    let posted = send(mailbox, |reply| Mail::Post {
        author: Author::System,
        blocks: vec![ContentBlock::Text(brief)],
        interrupt: false,
        reply,
    })
    .await;
    if posted != Some(Response::Ok) {
        return Err(ThreadError::Refused(format!(
            "the brief was not posted: {posted:?}"
        )));
    }
    let (tick, deadline) = threads.job_limits();
    let started = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(tick).await;
        if status(mailbox).await? == ThreadState::Idle {
            return Ok(None);
        }
        if started.elapsed() >= deadline {
            let _ = send(mailbox, |reply| Mail::Interrupt {
                by: Author::System,
                reply,
            })
            .await;
            tokio::time::sleep(tick).await;
            let _ = status(mailbox).await?;
            return Ok(Some(deadline));
        }
    }
}

/// Post the return of every job that ended without one: a daemon stopped
/// between a job's end and its post leaves the front thread's log short
/// of it. A job whose log shows a turn still open is left alone: its
/// thread may be another daemon's to finish, and a guess would post a
/// second return. The front's actor drops a return it already holds, so
/// this never posts one twice.
pub async fn post_unreturned(threads: Arc<ThreadTable>) {
    for (child, front) in threads.job_threads() {
        let Ok(events) = threads.events_from(child, 0) else {
            continue;
        };
        let never = never_started(&events);
        if !never && !ended(&events) {
            continue;
        }
        let Ok(front_events) = threads.events_from(front, 0) else {
            continue;
        };
        if returned(&front_events, child) {
            continue;
        }
        let payload = if never {
            JobFinishedPayload {
                job_thread: child,
                outcome: JobOutcome::Stopped,
                summary: "The job never started: the daemon stopped while it waited for a \
                          slot. Propose it again to run it."
                    .to_owned(),
                cost_usd: 0.0,
            }
        } else {
            job_return(child, &events, None)
        };
        let Ok((front_box, _)) = threads.open(front).await else {
            continue;
        };
        let posted = send(&front_box, |reply| Mail::JobFinished { payload, reply }).await;
        threads.close(front);
        if posted != Some(Response::Ok) {
            eprintln!("warn  job {child}: its return was not posted at start-up: {posted:?}");
        }
    }
}

/// Whether a job's log holds no message: its thread was made but it was
/// never seeded, because it was still waiting for a slot or was refused
/// one. A driver that later takes a slot for it finds its return posted
/// and does not run it.
pub fn never_started(events: &[Event]) -> bool {
    !events.iter().any(|e| e.kind == EventKind::UserMessage)
}

/// What `events` spent on `day` (UTC): the prices the runtime stamped on
/// model calls whose replies were written that day.
pub fn spent_on(events: &[Event], day: time::Date) -> f64 {
    events
        .iter()
        .filter(|event| {
            event.kind == EventKind::AssistantMessage
                && event.created_at.to_offset(time::UtcOffset::UTC).date() == day
        })
        .filter_map(|event| {
            serde_json::from_value::<AssistantMessagePayload>(event.payload.clone()).ok()
        })
        .filter_map(|payload| payload.usage.and_then(|usage| usage.cost_usd))
        .sum()
}

/// Whether a job's log shows no turn open: it holds a message and the
/// last `turn_ended` comes after the last message.
pub fn ended(events: &[Event]) -> bool {
    let last = |kind| events.iter().rev().find(|e| e.kind == kind).map(|e| e.seq);
    match (last(EventKind::UserMessage), last(EventKind::TurnEnded)) {
        (Some(message), Some(end)) => end > message,
        _ => false,
    }
}

/// Whether the front thread already holds `child`'s return.
pub fn returned(front_events: &[Event], child: Ulid) -> bool {
    front_events
        .iter()
        .filter(|e| e.kind == EventKind::JobFinished)
        .filter_map(|e| serde_json::from_value::<JobFinishedPayload>(e.payload.clone()).ok())
        .any(|p| p.job_thread == child)
}

/// This job's place among the front thread's jobs, counted from 1 in
/// start order: every approved job proposal in the front's log, this
/// one's included, since its approval is written before it starts. Read
/// from the log, so a number is never handed out twice, across restarts
/// too.
pub fn job_number(front_events: &[Event]) -> u32 {
    decision_records(front_events)
        .records
        .iter()
        .filter(|r| r.kind == DecisionKind::Job)
        .filter(|r| {
            r.answer
                .as_ref()
                .is_some_and(|a| a.answer == DecisionAnswer::Yes)
        })
        .map(|r| r.jobs.len().max(1) as u32)
        .sum()
}

/// The batches on `front_events` whose every job has returned and which
/// hold no `batch_returned` yet: what the front's actor appends next.
/// `batch_of` names the batch a returned job belongs to, from its masthead.
pub fn ungathered(
    front_events: &[Event],
    batch_of: impl Fn(Ulid) -> Option<Ulid>,
) -> Vec<BatchReturnedPayload> {
    let gathered: std::collections::HashSet<Ulid> = front_events
        .iter()
        .filter(|e| e.kind == EventKind::BatchReturned)
        .filter_map(|e| serde_json::from_value::<BatchReturnedPayload>(e.payload.clone()).ok())
        .map(|p| p.batch)
        .collect();
    let returned: Vec<Ulid> = front_events
        .iter()
        .filter(|e| e.kind == EventKind::JobFinished)
        .filter_map(|e| serde_json::from_value::<JobFinishedPayload>(e.payload.clone()).ok())
        .map(|p| p.job_thread)
        .collect();
    let batches: Vec<(Ulid, usize)> = decision_records(front_events)
        .records
        .iter()
        .filter(|r| r.kind == DecisionKind::Job && !r.jobs.is_empty())
        .filter(|r| {
            r.answer
                .as_ref()
                .is_some_and(|a| a.answer == DecisionAnswer::Yes)
        })
        .filter(|r| !gathered.contains(&r.id))
        .map(|r| (r.id, r.jobs.len()))
        .collect();
    if batches.is_empty() {
        return Vec::new();
    }
    let of: Vec<(Ulid, Option<Ulid>)> = returned.iter().map(|c| (*c, batch_of(*c))).collect();
    batches
        .into_iter()
        .filter_map(|(batch, size)| {
            let jobs: Vec<Ulid> = of
                .iter()
                .filter(|(_, b)| *b == Some(batch))
                .map(|(c, _)| *c)
                .collect();
            (jobs.len() >= size).then_some(BatchReturnedPayload { batch, jobs })
        })
        .collect()
}

/// A driven job's place in the working count, held for as long as its
/// driver runs: it joins as running and leaves when the driver ends,
/// whichever way that is.
struct Driven {
    working: Working,
    job: Ulid,
}

impl Driven {
    /// Join the listing as queued: the job holds no slot yet, so it is
    /// listed but not counted as working.
    fn queued(working: Working, job: Ulid) -> Self {
        working.register_as(job, JobState::Queued);
        Self { working, job }
    }

    /// The job holds a slot now.
    fn running(&self) {
        self.working.note_state(self.job, Some(JobState::Running));
        self.working.recount();
    }
}

impl Drop for Driven {
    fn drop(&mut self) {
        self.working.release(self.job);
    }
}

/// What a running job's thread state reads as on `/jobs`: waiting on a
/// person while it holds an ask, running otherwise.
pub fn job_state(state: &ThreadState) -> JobState {
    match state {
        ThreadState::AwaitingApproval { .. }
        | ThreadState::AwaitingHuman { .. }
        | ThreadState::AwaitingSwitch { .. } => JobState::WaitingOnYou,
        _ => JobState::Running,
    }
}

/// A job's row facts, from its log and, while a driver holds it, the
/// state the driver last noted: `driven` is that state, or `None` when no
/// driver here holds the job. An undriven job that ended reads as its
/// return would, and one cut off mid-turn as stopped.
pub fn job_facts(
    events: &[Event],
    driven: Option<Option<JobState>>,
) -> (Option<JobState>, Option<f64>) {
    let cost = Some(cost_of(events));
    if let Some(state) = driven {
        return (state, cost);
    }
    if never_started(events) {
        return (
            Some(JobState::Stopped {
                reason: "it never started".into(),
            }),
            cost,
        );
    }
    if !ended(events) {
        return (
            Some(JobState::Stopped {
                reason: "no daemon is running it".into(),
            }),
            cost,
        );
    }
    let child = events.first().map_or_else(Ulid::nil, |e| e.thread_id);
    let state = match job_return(child, events, None).outcome {
        JobOutcome::Finished => JobState::Done,
        JobOutcome::Failed => JobState::Stopped {
            reason: "it fell over".into(),
        },
        JobOutcome::Stopped => JobState::Stopped {
            reason: "it was stopped".into(),
        },
    };
    (Some(state), cost)
}

/// The first line of the job's brief: the work the person approved.
pub fn brief_line(events: &[Event]) -> Option<String> {
    events
        .iter()
        .find(|e| e.kind == EventKind::UserMessage)
        .and_then(|e| {
            serde_json::from_value::<aigentic_runtime::aigentic_log::UserMessagePayload>(
                e.payload.clone(),
            )
            .ok()
        })
        .map(|p| crate::threads::first_line_of(&text_of(&p.blocks)))
        .filter(|line| !line.trim().is_empty())
}

/// Whether a job's notice is one the front thread's watchers need: a
/// change of state, which carries a waiting permission request or
/// question, and the permission events that ask and settle one.
pub fn forwarded(notice: &Notice) -> bool {
    match notice {
        Notice::State { .. } => true,
        Notice::Event { event, .. } => matches!(
            event.kind,
            EventKind::PermissionRequested | EventKind::PermissionDecided
        ),
        _ => false,
    }
}

/// Subscribe to the job's thread and pass every forwarded notice to the
/// front thread's actor, tagged with the job, until either side goes.
/// `None` when the job's actor is already gone.
async fn forward(
    child_box: &Mailbox,
    front_box: Mailbox,
    job: Ulid,
    number: u32,
    working: Working,
) -> Option<tokio::task::JoinHandle<()>> {
    let (notices, mut rx) = mpsc::unbounded_channel();
    let (reply, ack) = oneshot::channel();
    child_box
        .send(Mail::Subscribe {
            from_seq: u64::MAX,
            notices,
            reply,
        })
        .ok()?;
    ack.await.ok()?;
    Some(tokio::spawn(async move {
        while let Some(notice) = rx.recv().await {
            if let Notice::State { state, .. } = &notice {
                working.note_state(job, Some(job_state(state)));
                working.recount();
            }
            if forwarded(&notice)
                && front_box
                    .send(Mail::JobNotice {
                        job,
                        number,
                        notice,
                    })
                    .is_err()
            {
                return;
            }
        }
    }))
}

async fn status(mailbox: &Mailbox) -> Result<ThreadState, ThreadError> {
    let (reply, rx) = oneshot::channel();
    mailbox
        .send(Mail::Status { reply })
        .map_err(|_| ThreadError::Gone)?;
    rx.await.map_err(|_| ThreadError::Gone)
}

/// Send one mail and wait for its reply; `None` when the actor is gone.
async fn send(
    mailbox: &Mailbox,
    mail: impl FnOnce(oneshot::Sender<Response>) -> Mail,
) -> Option<Response> {
    let (reply, rx) = oneshot::channel();
    mailbox.send(mail(reply)).ok()?;
    rx.await.ok()
}

/// What the job's log says about how it ended. `stopped` is the deadline
/// the driver interrupted it at, if it did.
pub fn job_return(child: Ulid, events: &[Event], stopped: Option<Duration>) -> JobFinishedPayload {
    let ended: Option<TurnEndedPayload> = events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::TurnEnded)
        .and_then(|event| serde_json::from_value(event.payload.clone()).ok());
    let last_words = events
        .iter()
        .rev()
        .filter(|event| event.kind == EventKind::AssistantMessage)
        .filter_map(|event| {
            serde_json::from_value::<AssistantMessagePayload>(event.payload.clone()).ok()
        })
        .map(|payload| text_of(&payload.blocks))
        .find(|text| !text.trim().is_empty());
    let interrupted = ended.as_ref().is_some_and(|e| e.reason == INTERRUPTED);
    let failed = ended
        .as_ref()
        .filter(|e| e.error.is_some() || e.reason.starts_with("provider_error"));
    // The last model reply was a final answer — words and no call — so a
    // failure after it came once the work was done.
    let answered = events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .and_then(|event| {
            serde_json::from_value::<AssistantMessagePayload>(event.payload.clone()).ok()
        })
        .is_some_and(|payload| {
            !payload
                .blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall(_)))
                && !text_of(&payload.blocks).trim().is_empty()
        });
    let (outcome, summary) = if stopped.is_some() || interrupted {
        let why = match stopped {
            Some(deadline) => {
                format!("The job was stopped: it was still running after {deadline:?}.")
            }
            None => "The job was stopped before it finished.".to_owned(),
        };
        let summary = match &last_words {
            Some(words) => format!("{why} Its last words:\n\n{}", one_screen(words)),
            None => why,
        };
        (JobOutcome::Stopped, summary)
    } else if let Some(ended) = failed
        && !answered
    {
        let (cause, again) = match &ended.error {
            Some(error) if error.is_transient() || matches!(error, ProviderError::Cut) => (
                format!("{} ({})", error.cause_line(), clipped(&error.to_string())),
                "The fault looks passing: starting the job again would likely get past it.",
            ),
            Some(error) => (
                format!("{} ({})", error.cause_line(), clipped(&error.to_string())),
                "Starting the job again would fail the same way until that is fixed.",
            ),
            None => (
                clipped(&ended.reason),
                "Read the job's own thread before starting it again.",
            ),
        };
        (
            JobOutcome::Failed,
            format!("The job fell over: {cause}. {again}"),
        )
    } else if let Some(ended) = failed {
        let cause = match &ended.error {
            Some(error) => error.cause_line(),
            None => clipped(&ended.reason),
        };
        let words = last_words.as_deref().unwrap_or_default();
        (
            JobOutcome::Finished,
            format!(
                "{}\n\nA call after this answer fell over ({cause}); the work above was done.",
                one_screen(words)
            ),
        )
    } else {
        let summary = match &last_words {
            Some(words) => one_screen(words),
            None => "The job finished without a word.".to_owned(),
        };
        (JobOutcome::Finished, summary)
    };
    JobFinishedPayload {
        job_thread: child,
        outcome,
        summary,
        cost_usd: cost_of(events),
    }
}

/// The sum of the prices the runtime stamped on the job's model calls; a
/// call on an unpriced endpoint adds nothing. Folded from `0.0` because
/// `Sum for f64` starts at `-0.0`, which prints as `$-0.00`.
fn cost_of(events: &[Event]) -> f64 {
    events
        .iter()
        .filter(|event| event.kind == EventKind::AssistantMessage)
        .filter_map(|event| {
            serde_json::from_value::<AssistantMessagePayload>(event.payload.clone()).ok()
        })
        .filter_map(|payload| payload.usage.and_then(|usage| usage.cost_usd))
        .fold(0.0, |total, cost| total + cost)
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The most characters of a provider's own error text a return quotes:
/// enough to name the fault, never a whole response body.
pub const JOB_ERROR_CHARS: usize = 300;

/// `text` cut at [`JOB_ERROR_CHARS`] characters, with `…` where it was
/// cut, so a failure's return stays one screen whatever the provider sent.
fn clipped(text: &str) -> String {
    if text.chars().count() <= JOB_ERROR_CHARS {
        return text.to_owned();
    }
    let kept: String = text.chars().take(JOB_ERROR_CHARS).collect();
    format!("{kept}…")
}

/// `text` whole when it fits in [`JOB_SUMMARY_CHARS`], else as many whole
/// lines as fit and a line saying where the rest is. A first line longer
/// than the limit is cut at a character boundary.
fn one_screen(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= JOB_SUMMARY_CHARS {
        return text.to_owned();
    }
    let mut kept = String::new();
    let mut count = 0;
    for line in text.lines() {
        let len = line.chars().count() + usize::from(!kept.is_empty());
        if count + len > JOB_SUMMARY_CHARS {
            break;
        }
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(line);
        count += len;
    }
    if kept.is_empty() {
        kept = text.chars().take(JOB_SUMMARY_CHARS).collect();
    }
    kept.push_str("\n\nThe rest is in the job's own thread.");
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use aigentic_runtime::aigentic_log::{
        DecisionAnsweredPayload, DecisionProposedPayload, DecisionStage, JobProposed, NewEvent,
        ThreadLog, project_body,
    };

    /// A job stopped before any priced call costs nothing, and the front
    /// thread's context must say so rather than a negative zero.
    #[test]
    fn a_job_with_no_priced_call_costs_exactly_zero() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ThreadLog::open(dir.path(), Ulid::generate()).unwrap();
        let payload = job_return(Ulid::generate(), &[], Some(JOB_DEADLINE));
        assert_eq!(payload.cost_usd.to_bits(), 0.0f64.to_bits());

        log.append(NewEvent {
            kind: EventKind::JobFinished,
            author: Author::System,
            payload: serde_json::to_value(&payload).unwrap(),
            parent_event: None,
        })
        .unwrap();
        let body = project_body(&log.read_all().unwrap()).unwrap();
        let text = body
            .iter()
            .flat_map(|message| message.blocks.iter())
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("cost $0.00"), "{text}");
        assert!(!text.contains("$-"), "{text}");
    }

    /// The return is one screen on the front thread, and a cut never
    /// leaves half a line or reads as a cut of the log.
    #[test]
    fn a_return_that_fits_is_given_whole_and_one_that_does_not_keeps_whole_lines() {
        let short = "found three call sites\nall fixed";
        assert_eq!(one_screen(short), short);

        let line = "x".repeat(JOB_SUMMARY_CHARS / 4);
        let long = [line.as_str(); 8].join("\n");
        let cut = one_screen(&long);
        let (kept, tail) = cut.split_once("\n\n").unwrap();
        assert!(kept.lines().all(|l| l == line), "only whole lines are kept");
        assert!(kept.chars().count() <= JOB_SUMMARY_CHARS);
        assert_eq!(tail, "The rest is in the job's own thread.");

        let one_line = "y".repeat(JOB_SUMMARY_CHARS * 2);
        let cut = one_screen(&one_line);
        let (kept, _) = cut.split_once("\n\n").unwrap();
        assert_eq!(kept.chars().count(), JOB_SUMMARY_CHARS);
    }

    /// Spend counts against the UTC day its reply was written on, and an
    /// unpriced reply counts as nothing.
    #[test]
    fn spend_counts_against_the_day_its_reply_was_written() {
        let priced = |cost: Option<f64>, at: &str| {
            let mut usage = serde_json::json!({"input_tokens": 1, "output_tokens": 1});
            if let Some(cost) = cost {
                usage["cost_usd"] = serde_json::json!(cost);
            }
            Event {
                id: Ulid::nil(),
                seq: 0,
                thread_id: Ulid::nil(),
                created_at: OffsetDateTime::parse(
                    at,
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap(),
                kind: EventKind::AssistantMessage,
                author: Author::System,
                payload: serde_json::json!({"blocks": [], "usage": usage}),
                parent_event: None,
            }
        };
        let events = [
            priced(Some(0.25), "2026-12-04T23:59:59Z"),
            priced(Some(0.5), "2026-12-05T00:00:00Z"),
            priced(Some(1.0), "2026-12-05T01:00:00+02:00"),
            priced(None, "2026-12-05T12:00:00Z"),
        ];
        let day = time::macros::date!(2026 - 12 - 05);
        assert_eq!(spent_on(&events, day), 0.5, "01:00+02:00 is the 4th in UTC");
        assert_eq!(spent_on(&events, day.previous_day().unwrap()), 1.25);
    }

    /// A job thread with no message never started: `/jobs` says so when
    /// no driver holds it, and the driver's own state wins while one does.
    #[test]
    fn a_job_that_never_started_reads_as_such_on_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ThreadLog::open(dir.path(), Ulid::generate()).unwrap();
        log.append(NewEvent {
            kind: EventKind::ThreadStarted,
            author: Author::System,
            payload: serde_json::json!({}),
            parent_event: None,
        })
        .unwrap();
        let events = log.read_all().unwrap();
        assert!(never_started(&events));
        assert_eq!(
            job_facts(&events, None).0,
            Some(JobState::Stopped {
                reason: "it never started".into()
            })
        );
        assert_eq!(
            job_facts(&events, Some(Some(JobState::Queued))).0,
            Some(JobState::Queued)
        );
        assert!(!never_started(&job_log(dir.path(), Vec::new())));
    }

    /// A job's log: the brief, then each `(kind, payload)` in order.
    fn job_log(dir: &std::path::Path, tail: Vec<(EventKind, serde_json::Value)>) -> Vec<Event> {
        let mut log = ThreadLog::open(dir, Ulid::generate()).unwrap();
        let brief = serde_json::json!({"blocks": [{"type": "text", "text": "the brief"}]});
        for (kind, payload) in std::iter::once((EventKind::UserMessage, brief)).chain(tail) {
            log.append(NewEvent {
                kind,
                author: Author::System,
                payload,
                parent_event: None,
            })
            .unwrap();
        }
        log.read_all().unwrap()
    }

    fn answer(text: &str) -> (EventKind, serde_json::Value) {
        (
            EventKind::AssistantMessage,
            serde_json::json!({"blocks": [{"type": "text", "text": text}]}),
        )
    }

    fn fell_over(error: ProviderError) -> (EventKind, serde_json::Value) {
        (
            EventKind::TurnEnded,
            serde_json::json!({
                "reason": format!("provider_error: {error}"),
                "error": serde_json::to_value(&error).unwrap(),
            }),
        )
    }

    /// A job that gave its answer and then lost a later call did its work:
    /// the person is told it finished, with the answer, and why a call
    /// failed after it.
    #[test]
    fn a_job_that_failed_after_its_answer_is_reported_finished() {
        let dir = tempfile::tempdir().unwrap();
        let events = job_log(
            dir.path(),
            vec![
                answer("Three callers: main, reload and the test helper."),
                fell_over(ProviderError::Http {
                    status: 503,
                    body: "busy".into(),
                }),
            ],
        );
        let payload = job_return(Ulid::generate(), &events, None);
        assert_eq!(payload.outcome, JobOutcome::Finished);
        assert!(
            payload.summary.starts_with("Three callers"),
            "{}",
            payload.summary
        );
        assert!(payload.summary.contains("fell over"), "{}", payload.summary);
    }

    /// A failure before any answer is a failure, and the person is told
    /// whether starting the job again could get past it.
    #[test]
    fn a_job_that_fell_over_says_whether_starting_it_again_would_help() {
        let dir = tempfile::tempdir().unwrap();
        let passing = job_log(
            dir.path(),
            vec![fell_over(ProviderError::Http {
                status: 503,
                body: "busy".into(),
            })],
        );
        let payload = job_return(Ulid::generate(), &passing, None);
        assert_eq!(payload.outcome, JobOutcome::Failed);
        assert!(
            payload.summary.contains("would likely get past it"),
            "{}",
            payload.summary
        );

        let lasting = job_log(
            dir.path(),
            vec![fell_over(ProviderError::Unsupported("tools".into()))],
        );
        let payload = job_return(Ulid::generate(), &lasting, None);
        assert_eq!(payload.outcome, JobOutcome::Failed);
        assert!(
            payload.summary.contains("fail the same way"),
            "{}",
            payload.summary
        );
    }

    /// A provider that answers a failure with a huge body still gives a
    /// one-screen return: the error is clipped and the advice kept whole,
    /// since the return sits in the front thread's context from then on.
    #[test]
    fn a_failures_return_stays_one_screen_whatever_the_provider_sent() {
        let dir = tempfile::tempdir().unwrap();
        let events = job_log(
            dir.path(),
            vec![fell_over(ProviderError::Http {
                status: 502,
                body: "x".repeat(200_000),
            })],
        );
        let payload = job_return(Ulid::generate(), &events, None);
        assert_eq!(payload.outcome, JobOutcome::Failed);
        assert!(
            payload.summary.chars().count() <= JOB_SUMMARY_CHARS,
            "{} characters",
            payload.summary.chars().count()
        );
        assert!(payload.summary.contains("HTTP 502"), "{}", payload.summary);
        assert!(
            payload.summary.ends_with("would likely get past it."),
            "the advice is whole: {}",
            payload.summary
        );
    }

    /// A job's row reads what its driver last noted while one holds it,
    /// and what its log says otherwise: done, fallen over, or cut off.
    #[test]
    fn a_jobs_row_reads_its_driver_or_else_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let running = job_log(dir.path(), vec![answer("still going")]);
        assert_eq!(
            job_facts(&running, Some(Some(JobState::WaitingOnYou))).0,
            Some(JobState::WaitingOnYou)
        );
        assert!(matches!(
            job_facts(&running, None).0,
            Some(JobState::Stopped { .. })
        ));
        let done = job_log(
            dir.path(),
            vec![
                answer("done"),
                (EventKind::TurnEnded, serde_json::json!({"reason": "done"})),
            ],
        );
        assert_eq!(job_facts(&done, None).0, Some(JobState::Done));
        let fell = job_log(
            dir.path(),
            vec![fell_over(ProviderError::Unsupported("tools".into()))],
        );
        assert!(matches!(
            job_facts(&fell, None).0,
            Some(JobState::Stopped { .. })
        ));
        assert_eq!(brief_line(&done).as_deref(), Some("the brief"));
    }

    /// The start-up repair touches only a job whose last turn has ended,
    /// and only when the front does not hold its return yet.
    #[test]
    fn only_an_ended_job_without_a_return_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let running = job_log(dir.path(), vec![answer("still going")]);
        assert!(!ended(&running), "no turn_ended after the brief");
        let done = job_log(
            dir.path(),
            vec![
                answer("done"),
                (EventKind::TurnEnded, serde_json::json!({"reason": "done"})),
            ],
        );
        assert!(ended(&done));

        let child = Ulid::generate();
        let mut front = ThreadLog::open(dir.path(), Ulid::generate()).unwrap();
        assert!(!returned(&front.read_all().unwrap(), child));
        front
            .append(NewEvent {
                kind: EventKind::JobFinished,
                author: Author::System,
                payload: serde_json::to_value(job_return(child, &done, None)).unwrap(),
                parent_event: None,
            })
            .unwrap();
        assert!(returned(&front.read_all().unwrap(), child));
        assert!(!returned(&front.read_all().unwrap(), Ulid::generate()));
    }

    /// Append a `kind` proposal answered `answer`, as the front's turn
    /// writes the pair.
    fn decide(log: &mut ThreadLog, kind: DecisionKind, answer: DecisionAnswer) {
        let proposed = log
            .append(NewEvent {
                kind: EventKind::DecisionProposed,
                author: Author::System,
                payload: serde_json::to_value(DecisionProposedPayload {
                    kind,
                    proposal: "a proposal".into(),
                    target: None,
                    reason: "a reason".into(),
                    call_id: None,
                    job: None,
                    stage: DecisionStage::Ask,
                    jobs: Vec::new(),
                })
                .unwrap(),
                parent_event: None,
            })
            .unwrap();
        log.append(NewEvent {
            kind: EventKind::DecisionAnswered,
            author: Author::System,
            payload: serde_json::to_value(DecisionAnsweredPayload {
                answer,
                correction: None,
                note: None,
            })
            .unwrap(),
            parent_event: Some(proposed.id),
        })
        .unwrap();
    }

    /// A batch proposal of `size` read-only jobs, answered with `answer`;
    /// its proposal's id, which is the batch's.
    fn decide_batch(log: &mut ThreadLog, size: usize, answer: DecisionAnswer) -> Ulid {
        let job = JobProposed {
            task: "a part".into(),
            brief: "read it".into(),
            read_only: true,
        };
        let proposed = log
            .append(NewEvent {
                kind: EventKind::DecisionProposed,
                author: Author::System,
                payload: serde_json::to_value(DecisionProposedPayload {
                    kind: DecisionKind::Job,
                    proposal: "start jobs".into(),
                    target: None,
                    reason: "a reason".into(),
                    call_id: None,
                    job: None,
                    jobs: vec![job; size],
                    stage: DecisionStage::Ask,
                })
                .unwrap(),
                parent_event: None,
            })
            .unwrap();
        log.append(NewEvent {
            kind: EventKind::DecisionAnswered,
            author: Author::System,
            payload: serde_json::to_value(DecisionAnsweredPayload {
                answer,
                correction: None,
                note: None,
            })
            .unwrap(),
            parent_event: Some(proposed.id),
        })
        .unwrap();
        proposed.id
    }

    fn note(log: &mut ThreadLog, kind: EventKind, payload: serde_json::Value) {
        log.append(NewEvent {
            kind,
            author: Author::System,
            payload,
            parent_event: None,
        })
        .unwrap();
    }

    fn returned_job(log: &mut ThreadLog, child: Ulid) {
        let payload = JobFinishedPayload {
            job_thread: child,
            outcome: JobOutcome::Finished,
            summary: "done".into(),
            cost_usd: 0.0,
        };
        note(
            log,
            EventKind::JobFinished,
            serde_json::to_value(payload).unwrap(),
        );
    }

    /// A batch is gathered only once every one of its jobs has returned,
    /// whatever else returned meanwhile, and never twice; a declined batch
    /// is never gathered.
    #[test]
    fn a_batch_is_gathered_once_its_last_job_returns_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ThreadLog::open(dir.path(), Ulid::generate()).unwrap();
        let batch = decide_batch(&mut log, 2, DecisionAnswer::Yes);
        let declined = decide_batch(&mut log, 2, DecisionAnswer::No);
        let (a, b, alone) = (Ulid::generate(), Ulid::generate(), Ulid::generate());
        let batch_of = |child: Ulid| (child == a || child == b).then_some(batch);

        returned_job(&mut log, a);
        returned_job(&mut log, alone);
        assert!(ungathered(&log.read_all().unwrap(), batch_of).is_empty());

        returned_job(&mut log, b);
        let due = ungathered(&log.read_all().unwrap(), batch_of);
        assert_eq!(
            due,
            vec![BatchReturnedPayload {
                batch,
                jobs: vec![a, b]
            }]
        );
        assert!(due.iter().all(|p| p.batch != declined));

        note(
            &mut log,
            EventKind::BatchReturned,
            serde_json::to_value(&due[0]).unwrap(),
        );
        assert!(
            ungathered(&log.read_all().unwrap(), batch_of).is_empty(),
            "a gathered batch is not gathered again"
        );
    }

    /// An approved batch uses one number per job, so a job started alone
    /// after a batch of three is the fourth, as `inspect_job` counts them.
    #[test]
    fn a_batch_uses_one_job_number_per_job() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ThreadLog::open(dir.path(), Ulid::generate()).unwrap();
        decide_batch(&mut log, 3, DecisionAnswer::Yes);
        assert_eq!(job_number(&log.read_all().unwrap()), 3);
        decide_batch(&mut log, 2, DecisionAnswer::No);
        decide(&mut log, DecisionKind::Job, DecisionAnswer::Yes);
        assert_eq!(job_number(&log.read_all().unwrap()), 4);
    }

    /// A job's number counts only the jobs a person said yes to, so a
    /// declined proposal or another kind of decision never uses one up.
    #[test]
    fn a_jobs_number_counts_the_approved_jobs_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ThreadLog::open(dir.path(), Ulid::generate()).unwrap();
        assert_eq!(job_number(&log.read_all().unwrap()), 0);
        decide(&mut log, DecisionKind::Job, DecisionAnswer::Yes);
        assert_eq!(job_number(&log.read_all().unwrap()), 1);
        decide(&mut log, DecisionKind::Job, DecisionAnswer::No);
        decide(&mut log, DecisionKind::Project, DecisionAnswer::Yes);
        assert_eq!(job_number(&log.read_all().unwrap()), 1);
        decide(&mut log, DecisionKind::Job, DecisionAnswer::Yes);
        assert_eq!(job_number(&log.read_all().unwrap()), 2);
    }

    /// The front thread is told what it may have to answer and nothing of
    /// the job's working: a model reply or a tool result stays in the
    /// job's own thread.
    #[test]
    fn only_state_and_permission_events_are_forwarded() {
        let dir = tempfile::tempdir().unwrap();
        let thread = Ulid::generate();
        let mut log = ThreadLog::open(dir.path(), thread).unwrap();
        let mut event = |kind| {
            log.append(NewEvent {
                kind,
                author: Author::System,
                payload: serde_json::json!({}),
                parent_event: None,
            })
            .unwrap()
        };
        let notice = |event| Notice::Event { thread, event };
        assert!(forwarded(&notice(event(EventKind::PermissionRequested))));
        assert!(forwarded(&notice(event(EventKind::PermissionDecided))));
        assert!(!forwarded(&notice(event(EventKind::AssistantMessage))));
        assert!(!forwarded(&notice(event(EventKind::ToolResult))));
        assert!(forwarded(&Notice::State {
            thread,
            state: ThreadState::Idle,
        }));
        assert!(!forwarded(&Notice::Note {
            thread,
            text: "a note".into(),
        }));
    }
}
