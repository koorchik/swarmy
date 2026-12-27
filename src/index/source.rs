//! Per-harness transcript discovery and incremental chunk reading for the index.
//!
//! Keeps harness dispatch in one place so `index::Index` stays harness-agnostic and future
//! harnesses (e.g. OpenCode) plug in here without growing `src/index/mod.rs`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::Connection;

use crate::agy::summaries as agy_summaries;
use crate::claude::files::{self, FileKind, TranscriptFile};
use crate::claude::seats::{Seat, SeatId};
use crate::claude::transcript;
use crate::core::harness::Harness;

/// An agent's transcript untouched for this long is quiet: its agent is done (or was given up),
/// and only a new message to it writes more.
const QUIET_AFTER_S: i64 = 30 * 60;

/// A quiet transcript is looked at in one hot refresh of so many. A long session has over a
/// thousand of them; a woken agent shows up this many ticks later at worst.
const QUIET_EVERY: usize = 10;

/// A running session's files, as last listed.
struct Listed {
    /// The dirs they were listed from, with their mtimes.
    dirs: Vec<(PathBuf, Option<SystemTime>)>,
    files: Vec<TranscriptFile>,
    /// Which of `files` were quiet when last looked at.
    quiet: Vec<bool>,
}

/// The listings of the running sessions kept between hot refreshes: a dir is listed again only
/// when a file was added to it.
#[derive(Default)]
pub(super) struct Listings {
    sessions: HashMap<(SeatId, String), Listed>,
    /// Counts the hot refreshes: whose turn it is among the quiet files.
    pass: usize,
}

impl Listings {
    /// Starts a hot refresh for the `live` sessions and forgets the others.
    pub(super) fn next_pass(&mut self, live: &[(SeatId, String)]) {
        self.pass = self.pass.wrapping_add(1);
        self.sessions.retain(|k, _| live.contains(k));
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl Listed {
    /// The files to look at in pass `pass`, at `now` (epoch seconds): the main transcript, the
    /// agents that wrote lately, and a share of the quiet ones.
    fn due(&mut self, pass: usize, now: i64) -> Vec<TranscriptFile> {
        let quiet_before =
            SystemTime::UNIX_EPOCH + Duration::from_secs((now - QUIET_AFTER_S).max(0) as u64);
        let mut out = Vec::new();
        for (i, (f, quiet)) in self.files.iter().zip(&mut self.quiet).enumerate() {
            if *quiet && !(i + pass).is_multiple_of(QUIET_EVERY) {
                continue;
            }
            *quiet = f.kind != FileKind::Main && mtime(&f.path).is_some_and(|t| t < quiet_before);
            out.push(f.clone());
        }
        out
    }
}

/// Lists every transcript file belonging to `seat`, dispatching by `seat.harness`.
pub(super) fn list_seat_files(seat: &Seat) -> Vec<TranscriptFile> {
    match seat.harness {
        Harness::Claude => files::list(seat),
        Harness::Agy => {
            let metas = agy_summaries::read_all(&seat.dir);
            crate::agy::meta::list_transcripts(&seat.id, &seat.dir, &metas)
        }
        Harness::Codex => crate::codex::meta::list_transcripts(&seat.id, &seat.dir),
    }
}

/// Reads the new bytes of `f` starting at `offset` using the harness-specific transcript parser.
pub(super) fn read_transcript_chunk(
    f: &TranscriptFile,
    offset: u64,
) -> std::io::Result<transcript::Chunk> {
    match f.harness {
        Harness::Claude => transcript::read_from(&f.path, offset),
        Harness::Agy => {
            let conv_id = if f.agent_id.is_empty() {
                f.session_id.as_str()
            } else {
                f.agent_id.as_str()
            };
            crate::agy::transcript::read_from(&f.path, offset, conv_id, f.default_cwd.as_deref())
        }
        Harness::Codex => crate::codex::rollout::read_from(&f.path, offset, &f.session_id),
    }
}

/// Lists transcript files recently modified in the `files` table (`mtime >= since`), hydrating
/// Antigravity files with targeted `conversation_summaries.db` metadata and Codex files with
/// their thread names.
pub(super) fn recent_files(
    conn: &Connection,
    seats: &[Seat],
    since: i64,
) -> anyhow::Result<Vec<TranscriptFile>> {
    let mut out: Vec<TranscriptFile> = Vec::new();
    let mut agy_recent: HashMap<SeatId, Vec<String>> = HashMap::new();
    {
        let mut st = conn.prepare(
            "SELECT path, seat, session_id, agent_id, kind FROM files WHERE mtime >= ?1",
        )?;
        let rows = st.query_map([since], |r| {
            let kind: String = r.get(4)?;
            let seat_id: SeatId = r.get(1)?;
            let session_id: String = r.get(2)?;
            let agent_id: String = r.get(3)?;
            let path = PathBuf::from(r.get::<_, String>(0)?);
            Ok((path, seat_id, session_id, agent_id, kind))
        })?;
        for r in rows {
            let (path, seat_id, session_id, agent_id, kind) = r?;
            // A file of a seat this process does not know (a harness turned off, a seat found
            // only through another process's environment) is not read: which parser fits it is
            // unknown, and a wrong one would move the offset past its spend.
            let Some(seat) = seats.iter().find(|s| s.id == seat_id) else {
                continue;
            };
            match seat.harness {
                Harness::Agy => {
                    let cid = if agent_id.is_empty() {
                        session_id
                    } else {
                        agent_id
                    };
                    agy_recent.entry(seat_id).or_default().push(cid);
                    continue;
                }
                Harness::Codex => {
                    let titles = crate::codex::meta::titles(&seat.dir);
                    out.extend(crate::codex::meta::transcript_file(&seat.id, path, &titles));
                    continue;
                }
                Harness::Claude => {}
            }
            // `files.kind` holds the tag only: a workflow agent's run is its dir, as listed.
            let kind = match kind.as_str() {
                "main" => FileKind::Main,
                "subagent" => FileKind::Subagent,
                // "workflow", the only other tag the column's CHECK allows.
                _workflow => FileKind::Workflow(files::workflow_run_of(&path)),
            };
            out.push(TranscriptFile {
                path,
                seat: seat_id,
                session_id,
                agent_id,
                kind,
                harness: Harness::Claude,
                default_cwd: None,
                session_title: None,
                inline_meta: None,
            });
        }
    }
    for (seat_id, cids) in agy_recent {
        if let Some(seat) = seats.iter().find(|s| s.id == seat_id) {
            let metas = agy_summaries::read_all(&seat.dir);
            for cid in &cids {
                if let Some(tf) =
                    crate::agy::meta::transcript_file(&seat.id, &seat.dir, cid, &metas)
                {
                    out.push(tf);
                }
            }
        }
    }
    Ok(out)
}

/// The files of a live session to look at in this hot refresh, at `now` (epoch seconds). Claude
/// Code's directory listings are kept by directory mtime, and its quiet files take turns
/// (`Listed::due`).
pub(super) fn session_files(
    listings: &mut Listings,
    seat: &Seat,
    sid: &str,
    now: i64,
) -> Vec<TranscriptFile> {
    match seat.harness {
        Harness::Agy => {
            let metas = agy_summaries::read_all(&seat.dir);
            return crate::agy::meta::list_session_transcripts(&seat.id, &seat.dir, sid, &metas);
        }
        // A thread is one rollout, found once and remembered (`codex::meta::find_rollout`).
        Harness::Codex => {
            let titles = crate::codex::meta::titles(&seat.dir);
            return crate::codex::meta::find_rollout(&seat.dir, sid)
                .and_then(|p| crate::codex::meta::transcript_file(&seat.id, p, &titles))
                .into_iter()
                .collect();
        }
        Harness::Claude => {}
    }
    let key = (seat.id.clone(), sid.to_string());
    let pass = listings.pass;
    if let Some(l) = listings.sessions.get_mut(&key)
        && !l.dirs.is_empty()
        && l.dirs.iter().all(|(d, t)| mtime(d) == *t)
    {
        return l.due(pass, now);
    }
    let list = files::list_session(seat, sid);
    // Watch the dirs that hold these files (main dir, subagents, workflow runs).
    let mut dirs: Vec<PathBuf> = list
        .iter()
        .filter_map(|f| f.path.parent().map(Path::to_path_buf))
        .collect();
    // Also dirs that may not exist yet: creating them is how a first subagent shows up.
    for f in list.iter().filter(|f| f.kind == FileKind::Main) {
        if let Some(pdir) = f.path.parent() {
            let base = pdir.join(sid);
            dirs.push(base.join("subagents").join("workflows"));
            dirs.push(base.join("subagents"));
            dirs.push(base);
        }
    }
    dirs.sort();
    dirs.dedup();
    let stamped = dirs
        .into_iter()
        .map(|d| {
            let t = mtime(&d);
            (d, t)
        })
        .collect();
    // A new agent's file lists the session again; what was quiet still is.
    let before = listings.sessions.remove(&key);
    let was_quiet: HashSet<&Path> = before
        .iter()
        .flat_map(|l| l.files.iter().zip(&l.quiet))
        .filter_map(|(f, quiet)| quiet.then_some(f.path.as_path()))
        .collect();
    let quiet = list
        .iter()
        .map(|f| was_quiet.contains(f.path.as_path()))
        .collect();
    let mut listed = Listed {
        dirs: stamped,
        files: list,
        quiet,
    };
    let due = listed.due(pass, now);
    listings.sessions.insert(key, listed);
    due
}

/// A woken agent answers within this long, or never: Claude Code woke 2,485 agents on the
/// machine this was measured on, 2,484 answered within four minutes (99.9% within 130 s), and
/// none of the rest ever did (the one exception was taken up again by a new message after 1.6
/// hours). One that has not answered by then did no more work and is finished; were it to
/// answer later, its new lines make it unfinished again.
const WAKE_ANSWERED_WITHIN_MS: i64 = 10 * 60 * 1000;

/// Whether the agent of an unchanged transcript finished since it was read. Claude Code writes
/// `"finished": true` into the agent's `meta.json` a moment after the agent's last transcript
/// line, so a refresh between the two has read the whole transcript with the old meta, and the
/// transcript never changes again; a workflow agent is finished by its run's record, written
/// when the run ends (`files::run_ended`). Cheap enough for every pass: a `stat` of the meta per
/// unfinished agent, which is read only when it is not older than the transcript (the one
/// written at the spawn is), and one look at each run's record per pass (`runs`: a run's agents
/// share it, and it can be large). An agent whose state the listing brought along (agy's
/// conversation summaries, `inline_meta`) costs nothing more: agy marks a subagent idle or
/// killed there, not with a transcript line. A wake-up (`woken`: when the agent was woken and has
/// not answered since, and `now`) that is not answered in time finishes it too.
pub(super) fn finished_late(
    f: &TranscriptFile,
    transcript: &std::fs::Metadata,
    (woken, now): (Option<i64>, i64),
    runs: &mut HashMap<PathBuf, bool>,
) -> bool {
    if woken.is_some_and(|t| now - t >= WAKE_ANSWERED_WITHIN_MS) {
        return true;
    }
    if let Some(meta) = &f.inline_meta {
        return meta.ended();
    }
    if run_ended(f, runs) {
        return true;
    }
    let Some(path) = f.meta_path() else {
        return false;
    };
    // No meta, or no times on this file system: nothing says it finished.
    let newer = match (
        std::fs::metadata(&path).and_then(|m| m.modified()),
        transcript.modified(),
    ) {
        (Ok(meta), Ok(transcript)) => meta >= transcript,
        (Err(_), Ok(_) | Err(_)) | (Ok(_), Err(_)) => false,
    };
    newer && files::read_meta(&path).is_some_and(|m| m.ended())
}

/// Whether the workflow run of `f`'s agent ended (`files::run_ended`), its record read once per
/// pass (`runs`): a run's agents share it, and it can be a few hundred KB.
pub(super) fn run_ended(f: &TranscriptFile, runs: &mut HashMap<PathBuf, bool>) -> bool {
    files::run_record(f).is_some_and(|record| {
        *runs
            .entry(record)
            .or_insert_with_key(|r| files::run_ended(r))
    })
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::claude::project::Resolver;
    use crate::core::pricing::PriceBook;
    use crate::index::query::{Counted, Filter};
    use crate::index::scenarios::{World, assistant, owner};

    /// A session with 700 agents long done (real ones have over a thousand): a hot refresh
    /// looks at its main transcript, the agents at work and a tenth of the quiet ones, and
    /// still finds a new agent at once and a woken one within ten passes.
    #[test]
    fn quiet_agents_take_turns_in_the_hot_refresh() {
        const AGENTS: usize = 700;
        let w = World::new(&["work"]);
        let line = |id: &str| {
            let ts = Utc::now().to_rfc3339();
            assistant(id, &ts, "claude-sonnet-5-5", "/w/shop", (100, 40), &[])
        };
        w.append("work", "s1", &[owner("acc-a"), line("main")]);
        for i in 0..AGENTS {
            w.write_subagent("work", "s1", &format!("a{i}"), &[line(&format!("m{i}"))]);
        }
        let mut idx = w.index("i.sqlite");
        w.refresh(&mut idx, &[], &PriceBook::builtin());
        // Two hours later nobody has written since.
        idx.set_now(Utc::now() + chrono::Duration::hours(2));
        let live = [(w.id("work"), "s1".to_string())];
        let mut resolver = Resolver::new(vec![]);
        let mut hot = |idx: &mut crate::index::Index| {
            idx.refresh_hot(&w.seats, &live, &[], &mut resolver, &PriceBook::builtin())
                .unwrap()
        };
        assert_eq!(hot(&mut idx).files_total, AGENTS + 1, "all of them once");
        let turns: Vec<usize> = (0..QUIET_EVERY)
            .map(|_| hot(&mut idx).files_total)
            .collect();
        assert!(turns.iter().all(|n| *n == AGENTS / 10 + 1), "{turns:?}");

        // A new agent: listed again, and the quiet ones stay quiet.
        w.write_subagent("work", "s1", "new", &[line("n1")]);
        let stats = hot(&mut idx);
        assert_eq!(stats.files_read, 1);
        assert!(stats.files_total <= AGENTS / 10 + 3, "{stats:?}");

        // An agent done long ago is woken and answers (the file grows in place).
        let before = idx.count(Counted::Requests).unwrap();
        let woken = w.seats[0]
            .projects_dir()
            .join("-w-proj/s1/subagents/agent-a123.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(woken)
            .unwrap();
        std::io::Write::write_all(&mut f, format!("{}\n", line("woken")).as_bytes()).unwrap();
        for _ in 0..QUIET_EVERY {
            hot(&mut idx);
        }
        assert_eq!(idx.count(Counted::Requests).unwrap(), before + 1);
        let all = crate::core::period::Period::All.span(idx.now(), None);
        assert_eq!(
            idx.total(all, &Filter::default()).unwrap().requests as usize,
            AGENTS + 3
        );
    }
}
