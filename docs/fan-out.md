# Lead and workers

Status: read-only fan-out built, 2026-12-05 · `docs/PLAN-portfolio.md` has the order

The pattern: a lead reads a task, hands parts of it to three or four
workers that run at the same time, and merges what they bring back. In
this harness the lead is the front thread (ADR 0002) and a worker is a
background job. A worker that writes files still shares the project's
working copy, so for now a batch is read-only; a working copy per
writing job is the plan's next step.

The front thread's model proposes a batch with `start_jobs`: two to
eight read-only jobs, each with a task and a brief, approved with one
answer. The jobs run at the same time, up to `[portfolio] max_jobs`, with
the rest waiting for a slot. When the last one returns, the front thread
starts a turn on its own and merges their summaries into one answer.
`docs/PLAN-portfolio.md` (fan-out and gather) has the details.

This page covers how to try it, what the harness takes from the usual
multi-agent stack, and how to set up the parts that need no code:
skills and MCP servers.

## Try it

Install `aigentic` from this repository and configure a model as in the
README's "Getting started". Any OpenAI-compatible endpoint or Anthropic
works. Set the profile's `max_context_tokens` to the model's window;
`aigentic doctor` warns when it is missing. Then:

1. **Set the limits** in `~/.config/aigentic/config.toml`:

   ```toml
   [portfolio]
   max_jobs = 4             # jobs that run at once; the rest wait for a slot
   daily_budget_usd = 10.0  # optional: past this, no new job starts that UTC day
   ```

   Check the setup with `aigentic doctor --probe`.
2. **Make the folder a project.** A thread in no project is refused a
   batch: `cd ~/Projects/some-repo && aigentic project init`.
3. **Start the front thread** with `aigentic`.
4. **Ask for work that splits into independent parts**, for example:
   "Compare serde, rkyv and bincode for our log format. Look at each one
   separately, then give me one recommendation." If the model doesn't
   fan out by itself, say so: "use start_jobs, one job per library".
5. **Approve once.** One prompt lists every part, and `y` starts them
   all. `/jobs` lists them as they run, and `/jobs <n>` opens one,
   read-only.
6. **Wait for the merge.** When the last job returns, the front thread
   starts a turn on its own and writes one answer from every job's
   summary, naming any job that failed or was stopped.
7. **Check the cost** with `/cost` in the thread, or `aigentic stats`
   afterwards.

Today a batch is 2 to 8 jobs, every job is read-only, `/jobs` doesn't
group a batch's jobs together, and the config is read when the daemon
starts, so a changed budget needs a restart.

## What is taken, and what is not

| Source | Used here as | Why |
| --- | --- | --- |
| `anthropics/skills` | Skills, vendored per machine | `SKILL.md` folders are a vendor-neutral format the harness already loads |
| `modelcontextprotocol/servers` | MCP servers in `aigentic.toml` | The harness has an MCP client; workers act through these tools |
| `anthropics/claude-cookbooks` (orchestrator-workers) | Design reference for the gather step | It is notebook code for one vendor's API; the harness keeps the model behind `Provider` |
| `anthropics/claude-code` | Not used | A different harness; its subagents are the thing being built here |
| `VoltAgent/awesome-claude-code-subagents` | Not used as is | `.claude/agents` files, which the harness never reads (`AGENTS.md`); one worth having is rewritten as a skill |
| `crewAIInc/crewAI`, `langchain-ai/langgraph` | Not used | Python frameworks that would replace the runtime, the event log and the policy, not extend them |

## Skills from `anthropics/skills`

Vendor them into your own config, not into this repository, so that no
third-party code lands in the repository and each person reviews what
their workers may load:

```bash
aigentic skills vendor https://github.com/anthropics/skills@c82f95bc9d46711013adb11f692bcd915f559ce0 --into user
aigentic skills check
```

That commit was checked on 2026-12-05:

- **Licences.** 18 of its 19 skills carry an Apache 2.0 `LICENSE.txt`.
  `doc-coauthoring` has no licence file; leave it rejected.
- **Names.** None collides with a skill this repository bundles.
- **The check** reports 1,674 findings over the 19 skills, every one
  `Pending`. Most are URLs and script files, which a reviewer reads and
  accepts or not. `claude-api` alone has 1,142.

Skills that suit workers on everyday work:

| Skill | Findings | What a worker does with it |
| --- | --- | --- |
| `pdf` | 24 | Read, fill and merge PDFs |
| `docx` | 68 | Read and write Word files |
| `xlsx` | 53 | Read and write spreadsheets, recalculate formulas |
| `pptx` | 64 | Read and write slide decks |
| `webapp-testing` | 11 | Drive a local web app with Playwright |
| `mcp-builder` | 64 | Write an MCP server for a tool that has none |

Leave `claude-api`, `academy-guide`, `discernment-nudge`,
`brand-guidelines` and `internal-comms` rejected. They are about one
vendor's API or one company's house style. The document skills run
Python scripts, so the machine needs Python and the libraries each
`SKILL.md` names.

To use a skill, accept it in `~/.config/aigentic/skills.lock.toml`
(`review = { by = "<you>", on = "<date>" }`), then enable it per
project:

```toml
[skills]
enabled = ["pdf", "xlsx"]
```

A skill that is not enabled is never offered. Loading a rejected skill
that is enabled fails with an error naming the skill.

## MCP servers from `modelcontextprotocol/servers`

The reference set at commit `e849e7c` is `everything`, `fetch`,
`filesystem`, `git`, `memory`, `sequentialthinking` and `time`. Two
cover what research workers need:

```toml
# Fetches a URL and returns it as Markdown. Every call asks first.
[[mcp_servers]]
name = "fetch"
transport = { stdio = { command = "uvx", args = ["mcp-server-fetch==2026.12.5"] } }
class = "network"

# Reads files under one folder. `--read-only` drops every tool that writes.
[[mcp_servers]]
name = "files"
transport = { stdio = { command = "npx", args = ["-y", "@modelcontextprotocol/server-filesystem@2.4.2", "--read-only", "/absolute/path/to/folder"] } }
class = "read"
```

**Give the folder as an absolute path.** A server starts in the daemon's
working directory, not the project's, so `.` names whatever folder the
daemon was started from. That can be a different folder for a shared
daemon or a job.

**Pin the version.** Unpinned, `npx` ran a cached
`server-filesystem` 1.0.0, which ignores `--read-only` and offers
`write_file`, `edit_file` and `move_file`. Under `class = "read"`
those would run without asking. Pinned to 2.4.2, the server offers
only its ten read tools. On 2026-12-05 both servers above were started
with these commands, the folder aside, and asked for their tool lists. `fetch`
offers one tool, `fetch`.

`class` is the risk class of every tool a server offers, and the policy
decides from it whether a call asks. Leave it at `network` (the
default) unless every tool the pinned version offers is in the lower
class.
