//! A real model's run of the lead-and-workers fan-out: a front thread is
//! asked a question about this repository, every job proposal is approved,
//! and the run ends at the merge turn, a model error or a time limit. It
//! calls the Anthropic API and spends money, so it is ignored by default:
//!
//! ```bash
//! AIGENTIC_ANTHROPIC_KEY=... AIGENTIC_REAL_OUT=/some/dir \
//!   cargo test -p aigentic-server --test real_fanout -- --ignored --nocapture
//! ```
//!
//! `AIGENTIC_REAL_MODEL` picks the model (default `claude-sonnet-5`) and
//! `AIGENTIC_REAL_MINUTES` the time limit (default 20). The logs stay in
//! `AIGENTIC_REAL_OUT` for reading afterwards.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use aigentic_api::{Notice, Response, ThreadState};
use aigentic_runtime::aigentic_core::{Author, ContentBlock, Event, EventKind, UserId};
use aigentic_runtime::aigentic_log::{
    AssistantMessagePayload, BatchReturnedPayload, DecisionProposedPayload, JobFinishedPayload,
    ThreadLog, ThreadStartedPayload, TurnEndedPayload,
};
use aigentic_runtime::{Mode, SwitchAnswer, SwitchCtx};
use aigentic_server::config::{Config, ProjectConfig, ServerConfig, UserConfig};
use aigentic_server::{Mail, Mailbox, NoReports, Profiles, ThreadTable};
use tokio::sync::{mpsc, oneshot};
use ulid::Ulid;

const QUESTION: &str = "How does a background job get from a person's yes to its return on \
the front thread in this repository? Look at the runtime side, the daemon's job driver and \
the terminal's job display separately, then give me one explanation that names the files and \
functions involved.";

const NUDGE: &str = "Use start_jobs for this: one read-only job each for the runtime side, the \
daemon's job driver and the terminal's job display.";

const HUMAN_REPLY: &str = "Your call: decide from the code, and say what you assumed.";

fn steve() -> Author {
    Author::User(UserId("steve".into()))
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

/// A copy of this repository's committed files, so the model's tools never
/// touch the checkout, with a project file of the test's own.
fn project_copy(into: &Path) -> PathBuf {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = into.join("p");
    std::fs::create_dir_all(&root).unwrap();
    let mut archive = Command::new("git")
        .args(["archive", "HEAD"])
        .current_dir(&repo)
        .stdout(Stdio::piped())
        .spawn()
        .expect("git runs");
    let unpacked = Command::new("tar")
        .args(["-x", "-C"])
        .arg(&root)
        .stdin(archive.stdout.take().expect("piped"))
        .status()
        .expect("tar runs");
    assert!(
        archive.wait().expect("git ends").success(),
        "git archives HEAD"
    );
    assert!(unpacked.success(), "the archive unpacks");
    // Upstream's build-loop notes would ride every call's prefix for nothing.
    let _ = std::fs::remove_dir_all(root.join(".aigentic/knowledge"));
    std::fs::create_dir_all(root.join(".aigentic")).unwrap();
    std::fs::write(
        root.join("aigentic.toml"),
        "[project]\nname = \"p\"\n[participants]\nsteve = \"admin\"\n[memory]\nenabled = false\n",
    )
    .unwrap();
    root
}

fn config(model: &str) -> Config {
    Config::parse(&format!(
        "default_profile = \"anthropic\"\nkeep_awake = false\n\
         [profiles.anthropic]\nprovider = \"anthropic\"\nmodel = \"{model}\"\n\
         api_key_env = \"AIGENTIC_ANTHROPIC_KEY\"\nmax_context_tokens = 200000\n\
         [profiles.anthropic.prices]\ninput = 2.0\noutput = 10.0\n\
         [profiles.anthropic.budget]\nmax_wall_time_secs = 900\n\
         [portfolio]\nmax_jobs = 3\ndaily_budget_usd = 5.0\n"
    ))
    .expect("the test's config parses")
}

async fn ask(mailbox: &Mailbox, mail: impl FnOnce(oneshot::Sender<Response>) -> Mail) -> Response {
    let (reply, rx) = oneshot::channel();
    mailbox.send(mail(reply)).unwrap();
    rx.await.unwrap()
}

async fn post(mailbox: &Mailbox, text: &str) {
    let posted = ask(mailbox, |reply| Mail::Post {
        author: steve(),
        blocks: vec![ContentBlock::Text(text.into())],
        interrupt: false,
        reply,
    })
    .await;
    assert_eq!(posted, Response::Ok);
}

fn events(threads: &Path, id: Ulid) -> Vec<Event> {
    ThreadLog::open(threads, id).unwrap().read_all().unwrap()
}

fn payloads<P: serde::de::DeserializeOwned>(events: &[Event], kind: EventKind) -> Vec<P> {
    events
        .iter()
        .filter(|e| e.kind == kind)
        .filter_map(|e| serde_json::from_value(e.payload.clone()).ok())
        .collect()
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Every job thread in `threads` whose masthead names `front` as its parent.
fn jobs_of(threads: &Path, front: Ulid) -> Vec<(Ulid, ThreadStartedPayload)> {
    std::fs::read_dir(threads)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".jsonl")?.parse::<Ulid>().ok()
        })
        .filter_map(|id| {
            let started =
                payloads::<ThreadStartedPayload>(&events(threads, id), EventKind::ThreadStarted)
                    .into_iter()
                    .next()?;
            (started.job && started.parent_thread == Some(front)).then_some((id, started))
        })
        .collect()
}

fn stamped_cost(events: &[Event]) -> f64 {
    payloads::<AssistantMessagePayload>(events, EventKind::AssistantMessage)
        .into_iter()
        .filter_map(|p| p.usage.and_then(|u| u.cost_usd))
        .fold(0.0, |total, cost| total + cost)
}

/// Whether the front holds a gathered batch with a model answer after it.
fn merged(front_events: &[Event]) -> bool {
    front_events
        .iter()
        .skip_while(|e| e.kind != EventKind::BatchReturned)
        .any(|e| e.kind == EventKind::AssistantMessage)
}

#[tokio::test]
#[ignore = "calls the Anthropic API and spends money; see the module doc"]
async fn a_real_model_fans_out_and_merges() {
    assert!(
        std::env::var("AIGENTIC_ANTHROPIC_KEY").is_ok(),
        "set AIGENTIC_ANTHROPIC_KEY (see the module doc)"
    );
    let model = env_or("AIGENTIC_REAL_MODEL", "claude-sonnet-5");
    let minutes: u64 = env_or("AIGENTIC_REAL_MINUTES", "20").parse().unwrap();
    let out = PathBuf::from(env_or(
        "AIGENTIC_REAL_OUT",
        &std::env::temp_dir()
            .join(format!("aigentic-real-{}", Ulid::generate()))
            .to_string_lossy(),
    ));
    std::fs::create_dir_all(&out).unwrap();
    let root = project_copy(&out);
    let threads = out.join("threads");
    let config = Arc::new(config(&model));
    let server = ServerConfig {
        listen: "unix".into(),
        idle_unload_secs: 3600,
        users: vec![UserConfig {
            name: "steve".into(),
            token_env: None,
            token: Some("t".into()),
        }],
        projects: vec![ProjectConfig {
            name: "p".into(),
            root,
        }],
        resume_runs: false,
    };
    let table = Arc::new(ThreadTable::new(
        config.clone(),
        out.join("cfg"),
        Arc::new(server),
        Arc::new(Profiles(config)),
        Arc::new(NoReports),
        threads.clone(),
        aigentic_server::awake::detect(false),
    ));
    table.with_job_limits(Duration::from_millis(250), Duration::from_secs(10 * 60));

    let front = table.create("p", steve(), true).await.unwrap().id;
    let (mailbox, _) = table.open(front).await.unwrap();
    let auto = ask(&mailbox, |reply| Mail::SetMode {
        mode: Mode::Auto,
        reply,
    })
    .await;
    assert_eq!(auto, Response::Ok);
    let (tx, mut notices) = mpsc::unbounded_channel();
    let (reply, opened) = oneshot::channel();
    mailbox
        .send(Mail::Subscribe {
            from_seq: 0,
            notices: tx,
            reply,
        })
        .unwrap();
    opened.await.unwrap();

    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(minutes * 60);
    println!("model {model} · logs in {}", out.display());
    post(&mailbox, QUESTION).await;
    let mut nudged = false;
    let ending = loop {
        let notice = match tokio::time::timeout_at(deadline, notices.recv()).await {
            Ok(Some(notice)) => notice,
            Ok(None) => break "the front thread closed".to_owned(),
            Err(_) => break format!("stopped at the {minutes}-minute limit"),
        };
        let Notice::State { state, .. } = notice else {
            continue;
        };
        match state {
            ThreadState::AwaitingSwitch { call_id, job, .. } => {
                let asked = job
                    .map(|j| j.task)
                    .unwrap_or_else(|| "a project switch".into());
                println!(
                    "\n[{:>4}s] approving:\n{asked}",
                    started.elapsed().as_secs()
                );
                let answered = ask(&mailbox, |reply| Mail::AnswerSwitch {
                    by: steve(),
                    call_id,
                    answer: SwitchAnswer::Yes,
                    ctx: SwitchCtx::none(),
                    reply,
                })
                .await;
                assert_eq!(answered, Response::Ok);
            }
            ThreadState::AwaitingHuman {
                call_id, question, ..
            } => {
                println!(
                    "\n[{:>4}s] the model asked: {question}",
                    started.elapsed().as_secs()
                );
                let answered = ask(&mailbox, |reply| Mail::Answer {
                    by: steve(),
                    call_id,
                    text: HUMAN_REPLY.into(),
                    reply,
                })
                .await;
                assert_eq!(answered, Response::Ok);
            }
            ThreadState::Idle => {
                let front_events = events(&threads, front);
                if merged(&front_events) {
                    break "merged".to_owned();
                }
                let ended = payloads::<TurnEndedPayload>(&front_events, EventKind::TurnEnded);
                if let Some(error) = ended.last().and_then(|e| e.error.clone()) {
                    break format!("the front's turn fell over: {error}");
                }
                let jobs = jobs_of(&threads, front).len();
                let returned =
                    payloads::<JobFinishedPayload>(&front_events, EventKind::JobFinished).len();
                let batched =
                    payloads::<DecisionProposedPayload>(&front_events, EventKind::DecisionProposed)
                        .iter()
                        .any(|p| !p.jobs.is_empty());
                if jobs > returned || batched {
                    continue; // jobs are out, or a batch is still gathering
                }
                if nudged {
                    break "no batch, even after the nudge".to_owned();
                }
                println!(
                    "\n[{:>4}s] no batch yet: nudging",
                    started.elapsed().as_secs()
                );
                nudged = true;
                post(&mailbox, NUDGE).await;
            }
            _ => {}
        }
    };

    let elapsed = started.elapsed();
    let front_events = events(&threads, front);
    println!(
        "\n=== ended: {ending} after {}s; nudged: {nudged}",
        elapsed.as_secs()
    );
    for p in payloads::<DecisionProposedPayload>(&front_events, EventKind::DecisionProposed) {
        println!(
            "\nproposed ({} jobs in a batch):\n{}",
            p.jobs.len(),
            p.proposal
        );
    }
    let mut total = stamped_cost(&front_events);
    let mut spans = Vec::new();
    for (id, started_payload) in jobs_of(&threads, front) {
        let job_events = events(&threads, id);
        let seeded = job_events
            .iter()
            .find(|e| e.kind == EventKind::UserMessage)
            .map(|e| e.created_at);
        let last = job_events.last().map(|e| e.created_at);
        let calls = job_events
            .iter()
            .filter(|e| e.kind == EventKind::ToolResult)
            .count();
        let cost = stamped_cost(&job_events);
        total += cost;
        println!(
            "\njob {id} (batch {:?}): {calls} tool calls, ${cost:.3}, seeded {seeded:?}, last {last:?}",
            started_payload.batch
        );
        if let (Some(a), Some(b)) = (seeded, last) {
            spans.push((a, b));
        }
    }
    if spans.len() > 1 {
        let latest_start = spans.iter().map(|s| s.0).max().unwrap();
        let earliest_end = spans.iter().map(|s| s.1).min().unwrap();
        println!(
            "\nall jobs overlapped in time: {}",
            latest_start < earliest_end
        );
    }
    for p in payloads::<JobFinishedPayload>(&front_events, EventKind::JobFinished) {
        println!(
            "\n--- return of {} ({:?}, ${:.3}) ---\n{}",
            p.job_thread, p.outcome, p.cost_usd, p.summary
        );
    }
    for p in payloads::<BatchReturnedPayload>(&front_events, EventKind::BatchReturned) {
        println!("\nbatch {} gathered {} jobs", p.batch, p.jobs.len());
    }
    if let Some(answer) =
        payloads::<AssistantMessagePayload>(&front_events, EventKind::AssistantMessage).last()
    {
        println!(
            "\n=== the front's last answer ===\n{}",
            text_of(&answer.blocks)
        );
    }
    println!("\ntotal stamped cost: ${total:.3}");
    assert_eq!(ending, "merged", "the run did not reach a merge");
}
