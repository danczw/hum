use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use sysinfo::{Pid, System};

use crate::claude::{self, Name, SessionFile, SessionId};
use crate::copilot::Copilot;
use crate::host::{Host, ProcHost};
use crate::label::{Label, cut};

/// Process names that mark the root of an agent session.
const AGENTS: &[&str] = &[
    "claude",
    "codex",
    "cursor-agent",
    "aider",
    "gemini",
    "opencode",
    "copilot",
];

/// Interpreters that may run an agent as a script, e.g. `node /usr/bin/codex`.
/// Version suffixes are ignored, so `python3.12` counts as `python`.
const RUNTIMES: &[&str] = &["node", "bun", "deno", "python"];

/// Env vars an agent sets in every process it spawns, holding the agent's
/// pid, by agent kind. Add one only once verified on a real session.
const MARKERS: &[(&str, &str)] = &[("claude", "CLAUDE_PID")];

/// An agent kind and the agent pid its marker holds.
type Marker = (&'static str, Pid);

/// Span of tree cpu averaged to call a session busy, for agents without a
/// reported status, see [`Agent::reported`].
const BUSY_SPAN: Duration = Duration::from_secs(5);
/// Mean tree cpu, in cores, above which a session counts as busy. A claude
/// session idle at its prompt measured 0.006 to 0.024, one waiting on a tool
/// 0.04 to 0.07.
const BUSY_CORES: f32 = 0.03;

/// The process fields detection needs, copied out of sysinfo so detection
/// runs on plain data.
#[cfg_attr(test, derive(Clone))]
pub struct ProcInfo {
    pub pid: Pid,
    pub parent: Option<Pid>,
    pub start: u64,
    pub name: OsString,
    pub cmd: Vec<OsString>,
    pub cpu: f32,
    pub mem: u64,
    /// None when /proc/<pid>/cwd is unreadable.
    pub cwd: Option<PathBuf>,
}

/// The process `pid` if it is still the one started at `start`, not a
/// reuse of its pid.
pub fn live(procs: &HashMap<Pid, ProcInfo>, pid: Pid, start: u64) -> Option<&ProcInfo> {
    procs.get(&pid).filter(|p| p.start == start)
}

pub fn snapshot(sys: &System) -> HashMap<Pid, ProcInfo> {
    sys.processes()
        .values()
        .map(|p| {
            let info = ProcInfo {
                pid: p.pid(),
                parent: p.parent(),
                start: p.start_time(),
                name: p.name().to_owned(),
                cmd: p.cmd().to_vec(),
                cpu: p.cpu_usage(),
                mem: p.memory(),
                cwd: p.cwd().map(Path::to_path_buf),
            };
            (info.pid, info)
        })
        .collect()
}

/// Names a process across ticks; the start time tells a reused pid apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProcKey {
    pub pid: Pid,
    pub start: u64,
}

pub struct Proc {
    pub pid: Pid,
    pub name: String,
    pub cpu: f32,
    pub mem: u64,
    pub depth: usize,
    pub start: u64,
}

impl Proc {
    fn new(p: &ProcInfo, depth: usize) -> Self {
        Self {
            pid: p.pid,
            name: display_name(&p.name, &p.cmd),
            cpu: p.cpu,
            mem: p.mem,
            depth,
            start: p.start,
        }
    }

    pub fn key(&self) -> ProcKey {
        ProcKey {
            pid: self.pid,
            start: self.start,
        }
    }
}

/// How long a subagent may go without writing before it counts as stopped,
/// see [`claude::running_subagents`] and [`crate::copilot`]. A minute past
/// Claude Code's longest Bash timeout, 10 minutes, so a subagent waiting on
/// one command stays listed.
pub const SUBAGENT_QUIET: Duration = Duration::from_secs(660);

/// A subagent an agent runs inside its own process, so it has no pid.
#[derive(Clone)]
pub struct Subagent {
    /// The `<id>` in `agent-<id>.meta.json`, or Copilot's `agentId`.
    pub id: String,
    /// The meta file's `name`, else its `agentType`, e.g. `Explore`; for
    /// Copilot its `agentDisplayName`.
    pub kind: String,
}

pub struct Agent {
    pub kind: &'static str,
    /// Named after the agent process's cwd, see [`project`].
    pub project: String,
    /// The agent process first, then its descendants depth-first.
    pub procs: Vec<Proc>,
    /// Tree cpu in percent of one core, counting children that exited since
    /// the last tick, see [`TreeCpu::update`]; sysinfo's sum over `procs`
    /// until that has a value. Per-process rows count only their own cpu, so
    /// their sum can fall short of this.
    pub cpu: f32,
    /// Tree cpu above [`BUSY_CORES`] over a full window, set by
    /// [`BusyTracker::update`].
    pub cpu_busy: bool,
    /// Busy or idle as the agent itself reports it, see
    /// [`SessionFile::busy`]; None leaves [`Agent::busy`] to tree cpu.
    pub reported: Option<bool>,
    /// Tells apart agents of the same kind and project, see [`name_sessions`];
    /// None when the agent is the only one.
    pub session: Option<String>,
    /// Names the directory of its subagents, see [`SessionId`].
    pub session_id: Option<SessionId>,
    /// Set from [`claude::running_subagents`] or [`Copilot::update`];
    /// empty for other agents.
    pub subagents: Vec<Subagent>,
}

impl Agent {
    pub fn mem(&self) -> u64 {
        self.procs.iter().map(|p| p.mem).sum()
    }

    /// The agent process itself, first of [`Agent::procs`].
    pub fn root(&self) -> &Proc {
        &self.procs[0]
    }

    pub fn key(&self) -> ProcKey {
        self.root().key()
    }

    /// True while a subagent runs, as the session may sit at its prompt
    /// while a background subagent works; else [`Agent::reported`], else
    /// [`Agent::cpu_busy`].
    pub fn busy(&self) -> bool {
        !self.subagents.is_empty() || self.reported.unwrap_or(self.cpu_busy)
    }

    pub fn holds(&self, of: ProcKey) -> bool {
        self.procs.iter().any(|p| p.key() == of)
    }

    /// Rows below the agent in its tree: processes and subagents.
    pub fn children(&self) -> usize {
        self.procs.len() - 1 + self.subagents.len()
    }

    pub fn has_children(&self) -> bool {
        self.children() > 0
    }

    pub fn label(&self) -> Label {
        Label {
            kind: self.kind,
            project: Some(self.project.clone()),
            session: self.session.clone(),
        }
    }
}

/// `extra` holds the names added with `--agent`, matched after [`AGENTS`].
/// Claude sessions read their file from `config`, see
/// [`claude::read_session`].
pub fn scan(
    procs: &HashMap<Pid, ProcInfo>,
    home: Option<&Path>,
    extra: &[&'static str],
    config: Option<&Path>,
    host: &impl Host,
) -> Vec<Agent> {
    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for p in procs.values() {
        if let Some(parent) = p.parent {
            children.entry(parent).or_default().push(p.pid);
        }
    }
    for kids in children.values_mut() {
        kids.sort_unstable();
    }

    let kinds: HashMap<Pid, &'static str> = procs
        .values()
        .filter_map(|p| Some((p.pid, agent_kind(&p.name, &p.cmd, extra)?)))
        .collect();
    let mut agents: Vec<Agent> = kinds
        .iter()
        // Agents started by another agent belong to that agent's tree.
        // A pid-reuse cycle leads back to the agent; it still roots its tree.
        .filter(|&(&pid, _)| {
            let parent = procs.get(&pid).and_then(|p| p.parent);
            !ancestors(procs, parent)
                .take_while(|&p| p != pid)
                .any(|p| kinds.contains_key(&p))
        })
        .map(|(&pid, &kind)| {
            let mut tree = Vec::new();
            walk(procs, &children, pid, 0, &mut tree);
            Agent {
                kind,
                project: project(procs[&pid].cwd.as_deref(), home),
                // sysinfo's sum until TreeCpu has a previous tick
                cpu: tree.iter().map(|p| p.cpu).sum(),
                procs: tree,
                cpu_busy: false,
                reported: None,
                session: None,
                session_id: None,
                subagents: Vec::new(),
            }
        })
        .collect();
    // oldest first, so a new agent lands at the bottom and rows hold still
    // while agents work
    agents.sort_by_key(|a| (a.root().start, a.root().pid));
    let files: Vec<Option<SessionFile>> = agents
        .iter()
        .map(|a| session_file(&procs[&a.root().pid], a.kind, config, host))
        .collect();
    name_sessions(procs, &mut agents, &files);
    for (agent, file) in agents.iter_mut().zip(files) {
        let Some(file) = file else { continue };
        agent.reported = file.busy;
        agent.session_id = file.id;
    }
    agents
}

/// Names each agent that shares its kind and project with another one.
/// First hit wins: a name the user or Claude Code gave in the session
/// file, `--name` in argv, the file's derived name without its leading
/// `<project>-`, then the 1-based rank by start time in the group. Names
/// taken twice in a group, or equal to a rank, fall back to the rank too.
/// `agents` come in start order, `files` holds each one's [`session_file`].
fn name_sessions(
    procs: &HashMap<Pid, ProcInfo>,
    agents: &mut [Agent],
    files: &[Option<SessionFile>],
) {
    debug_assert!(agents.is_sorted_by_key(|a| (a.root().start, a.root().pid)));
    let mut groups: HashMap<(&str, String), Vec<usize>> = HashMap::new();
    for (i, a) in agents.iter().enumerate() {
        groups
            .entry((a.kind, a.project.clone()))
            .or_default()
            .push(i);
    }
    for group in groups.into_values().filter(|g| g.len() > 1) {
        let names: Vec<Option<String>> = group
            .iter()
            .map(|&i| {
                let agent = &agents[i];
                let info = &procs[&agent.root().pid];
                let name = files[i].as_ref().and_then(|f| f.name.as_ref());
                let given = match name {
                    Some(Name::Given(n)) => Some(n.clone()),
                    _ => None,
                };
                given
                    .or_else(|| argv_name(&info.cmd))
                    .or_else(|| {
                        let Some(Name::Derived(name)) = name else {
                            return None;
                        };
                        let prefix = format!("{}-", agent.project);
                        Some(name.strip_prefix(&prefix).unwrap_or(name).to_string())
                    })
                    .filter(|n| !n.is_empty())
            })
            .collect();
        let ranks = 1..=group.len();
        // A name like `2` could match another agent's rank.
        let taken = |n: &String| {
            names.iter().filter(|m| m.as_ref() == Some(n)).count() > 1
                || n.parse().is_ok_and(|r| ranks.contains(&r))
        };
        for (rank, (&i, name)) in group.iter().zip(&names).enumerate() {
            agents[i].session = Some(match name {
                Some(n) if !taken(n) => n.clone(),
                _ => (rank + 1).to_string(),
            });
        }
    }
}

/// A claude agent's session file, when it names the agent's cwd.
fn session_file(
    info: &ProcInfo,
    kind: &str,
    config: Option<&Path>,
    host: &impl Host,
) -> Option<SessionFile> {
    (kind == "claude")
        .then(|| claude::read_session(config?, info.pid, host))
        .flatten()
        .filter(|f| f.cwd.is_some() && f.cwd.as_deref() == info.cwd.as_deref())
}

/// The value of `--name <n>` or `--name=<n>` in argv.
fn argv_name(cmd: &[OsString]) -> Option<String> {
    let mut args = cmd.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(arg) = args.next() {
        if arg == "--name" {
            // `--name -p` means the value is missing
            return args
                .next()
                .filter(|n| !n.starts_with('-'))
                .map(str::to_string);
        }
        if let Some(name) = arg.strip_prefix("--name=") {
            return Some(name.to_string());
        }
    }
    None
}

/// `from` and the parents above it. A pid reused while sysinfo read the
/// table can close a cycle, so the walk stops after one pass over `procs`.
fn ancestors(procs: &HashMap<Pid, ProcInfo>, from: Option<Pid>) -> impl Iterator<Item = Pid> {
    std::iter::successors(from, |p| procs.get(p)?.parent).take(procs.len())
}

fn walk(
    procs: &HashMap<Pid, ProcInfo>,
    children: &HashMap<Pid, Vec<Pid>>,
    pid: Pid,
    depth: usize,
    out: &mut Vec<Proc>,
) {
    let Some(p) = procs.get(&pid) else { return };
    out.push(Proc::new(p, depth));
    if let Some(kids) = children.get(&pid) {
        // a cycle below the root runs through the root, see [`ancestors`]
        let root = out[0].pid;
        for &kid in kids.iter().filter(|&&kid| kid != root) {
            walk(procs, children, kid, depth + 1, out);
        }
    }
}

fn agent_kind(name: &OsStr, cmd: &[OsString], extra: &[&'static str]) -> Option<&'static str> {
    let match_agent = |name: &OsStr| match_agent(name, extra);
    let program = cmd.first().map(|a| basename(a));
    if let Some(kind) = program.and_then(match_agent).or_else(|| match_agent(name)) {
        return Some(kind);
    }
    if !is_runtime(&program?.to_string_lossy()) {
        return None;
    }
    // Only the script or `-m` module names the agent; later arguments are
    // its own, e.g. `python -m pytest tests/gemini`.
    let mut args = cmd[1..].iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-m") => return args.next().and_then(|m| match_agent(m)),
            // Python flags that take a separate value, e.g. `python -X dev`.
            Some("-X" | "-W") => {
                args.next();
            }
            // Flags, and the subcommand in `bun run` or `deno run`.
            Some(a) if a.starts_with('-') || a == "run" => {}
            _ => return match_agent(basename(arg)),
        }
    }
    None
}

/// True for an interpreter in [`RUNTIMES`], with or without a version
/// suffix.
pub fn is_runtime(program: &str) -> bool {
    RUNTIMES.contains(&program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'))
}

fn match_agent(name: &OsStr, extra: &[&'static str]) -> Option<&'static str> {
    AGENTS
        .iter()
        .chain(extra)
        .copied()
        .find(|a| OsStr::new(a) == name)
}

/// sysinfo keeps a pid's name from before an exec, but cmd is re-read every
/// tick, so name the process after what it runs now.
pub fn display_name(name: &OsStr, cmd: &[OsString]) -> String {
    cmd.first()
        .map_or(name, |a| basename(a))
        .to_string_lossy()
        .into_owned()
}

fn basename(arg: &OsStr) -> &OsStr {
    Path::new(arg).file_name().unwrap_or(arg)
}

/// Resolves `$HOME` so a symlinked home still matches the kernel's resolved
/// cwd. Falls back to the raw value when it cannot be resolved.
pub fn canonical_home(raw: Option<OsString>) -> Option<PathBuf> {
    let raw = PathBuf::from(raw?);
    Some(raw.canonicalize().unwrap_or(raw))
}

/// Names a session's project after its working directory: `~` for the home
/// directory, `?` when the cwd is unreadable. A deleted cwd keeps the
/// kernel's ` (deleted)` suffix, e.g. `old (deleted)`.
fn project(cwd: Option<&Path>, home: Option<&Path>) -> String {
    let Some(cwd) = cwd else {
        return "?".into();
    };
    if home == Some(cwd) {
        return "~".into();
    }
    cwd.file_name()
        .map_or_else(|| cwd.to_string_lossy(), |n| n.to_string_lossy())
        .into_owned()
}

pub struct Orphan {
    pub pid: Pid,
    pub name: String,
    /// The session that spawned it.
    pub from: Label,
    pub start: u64,
    pub cpu: f32,
    pub mem: u64,
}

impl Orphan {
    fn new(p: &ProcInfo, from: Label) -> Self {
        Self {
            pid: p.pid,
            name: display_name(&p.name, &p.cmd),
            from,
            start: p.start,
            cpu: p.cpu,
            mem: p.mem,
        }
    }

    pub fn key(&self) -> ProcKey {
        ProcKey {
            pid: self.pid,
            start: self.start,
        }
    }
}

/// The session a port's process belongs to: `claude/hum`, or
/// `orphan:claude/hum` when the process outlived it.
#[derive(Clone, Debug, PartialEq)]
pub struct Owner {
    pub label: Label,
    pub orphan: bool,
}

impl Owner {
    const ORPHAN: &str = "orphan:";

    /// Up to `max` chars; a cut shortens the label and keeps `orphan:`
    /// whole while it fits.
    pub fn fit(&self, max: usize) -> String {
        match self.orphan {
            true if max <= Self::ORPHAN.len() => cut(Self::ORPHAN, max),
            true => {
                let room = max.saturating_sub(Self::ORPHAN.len());
                format!("{}{}", Self::ORPHAN, self.label.fit(room))
            }
            false => self.label.fit(max),
        }
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.orphan {
            f.write_str(Self::ORPHAN)?;
        }
        write!(f, "{}", self.label)
    }
}

/// Remembers which processes agents spawned, to spot the ones left behind.
/// Only catches orphans whose agent tree changed while hum was running, so
/// it covers agents without a [`MARKERS`] entry.
#[derive(Default)]
pub struct OrphanTracker {
    /// pid -> (spawning session, start time); start time guards against
    /// pid reuse. The label is stored so it survives the agent exiting.
    seen: HashMap<Pid, (Label, u64)>,
}

impl OrphanTracker {
    pub fn update(&mut self, procs: &HashMap<Pid, ProcInfo>, agents: &[Agent]) -> Vec<Orphan> {
        self.seen
            .retain(|&pid, (_, start)| live(procs, pid, *start).is_some());

        let mut current = HashSet::new();
        for agent in agents {
            let label = agent.label();
            for p in &agent.procs[1..] {
                current.insert(p.pid);
                self.seen.insert(p.pid, (label.clone(), p.start));
            }
        }
        // A nested agent whose parent agent exited is now a root, not an orphan.
        for agent in agents {
            self.seen.remove(&agent.root().pid);
        }

        let mut orphans: Vec<Orphan> = self
            .seen
            .iter()
            .filter(|(pid, _)| !current.contains(pid))
            // pruned above, so each one still runs as the process seen
            .filter_map(|(pid, (from, _))| Some(Orphan::new(procs.get(pid)?, from.clone())))
            .collect();
        orphans.sort_by_key(|o| o.pid);
        orphans
    }
}

/// Finds orphans by the [`MARKERS`] their agent left in their environment,
/// including ones from before hum started.
pub struct EnvOrphans {
    /// hum itself inherits the markers when started from an agent's shell.
    me: Pid,
    /// pid -> (start time, marker); start time guards against pid reuse.
    /// The marker is None when unset or unreadable. The environment is
    /// fixed at exec, so each process is read once.
    markers: HashMap<Pid, (u64, Option<Marker>)>,
}

impl EnvOrphans {
    pub fn new(me: Pid) -> Self {
        Self {
            me,
            markers: HashMap::new(),
        }
    }

    /// Lists marked processes outside every agent tree, unsorted.
    pub fn update(
        &mut self,
        procs: &HashMap<Pid, ProcInfo>,
        agents: &[Agent],
        home: Option<&Path>,
        extra: &[&'static str],
        host: &impl Host,
    ) -> Vec<Orphan> {
        self.markers
            .retain(|&pid, (start, _)| live(procs, pid, *start).is_some());

        let tracked: HashSet<Pid> = agents
            .iter()
            .flat_map(|a| a.procs.iter().map(|p| p.pid))
            .collect();
        procs
            .values()
            .filter(|p| p.pid != self.me && !tracked.contains(&p.pid))
            .filter_map(|p| {
                let (kind, agent) = self
                    .markers
                    .entry(p.pid)
                    .or_insert_with(|| (p.start, host.environ(p.pid).and_then(|env| marker(&env))))
                    .1?;
                // Still under its agent, which scan did not recognise as a
                // session, e.g. `node cli.js`.
                if ancestors(procs, p.parent).any(|p| p == agent) {
                    return None;
                }
                // A reused pid is younger than the processes it marks.
                let agent = procs.get(&agent).filter(|a| {
                    a.start <= p.start && agent_kind(&a.name, &a.cmd, extra) == Some(kind)
                });
                let session = agent
                    .and_then(|a| agents.iter().find(|r| r.root().pid == a.pid))
                    .and_then(|r| r.session.clone());
                let from = Label {
                    kind,
                    project: agent.map(|a| project(a.cwd.as_deref(), home)),
                    session,
                };
                Some(Orphan::new(p, from))
            })
            .collect()
    }
}

/// The first [`MARKERS`] entry set in a raw `/proc/<pid>/environ`.
fn marker(environ: &[u8]) -> Option<Marker> {
    environ.split(|&b| b == 0).find_map(|var| {
        let var = std::str::from_utf8(var).ok()?;
        let (name, value) = var.split_once('=')?;
        let &(kind, _) = MARKERS.iter().find(|(_, m)| *m == name)?;
        Some((kind, Pid::from_u32(value.parse().ok()?)))
    })
}

/// Which agent or orphan the process `pid` started at `start` belongs to,
/// for tagging ports. A reused pid matches neither.
pub fn owner(agents: &[Agent], orphans: &[Orphan], pid: Pid, start: u64) -> Option<Owner> {
    let of = ProcKey { pid, start };
    if let Some(agent) = agents.iter().find(|a| a.holds(of)) {
        return Some(Owner {
            label: agent.label(),
            orphan: false,
        });
    }
    let orphan = orphans.iter().find(|o| o.key() == of)?;
    Some(Owner {
        label: orphan.from.clone(),
        orphan: true,
    })
}

/// Joins both orphan lists by pid. The tracker's entry wins: it keeps the
/// project after the agent exits.
fn merge(mut tracked: Vec<Orphan>, env: Vec<Orphan>) -> Vec<Orphan> {
    let seen: HashSet<Pid> = tracked.iter().map(|o| o.pid).collect();
    tracked.extend(env.into_iter().filter(|o| !seen.contains(&o.pid)));
    tracked.sort_by_key(|o| o.pid);
    tracked
}

/// sysinfo reports process cpu as percent of one core; this is cores used.
fn cores(pct: f32) -> f32 {
    pct / 100.0
}

/// Remembers each session's recent tree cpu to tell busy from idle.
pub struct BusyTracker {
    /// (root pid, start time) -> tree cpu per tick, newest last; start time
    /// guards against pid reuse.
    samples: HashMap<ProcKey, VecDeque<f32>>,
    /// Ticks averaged, see [`busy_window`].
    window: usize,
}

/// Ticks that cover [`BUSY_SPAN`] at `tick`, at least one.
fn busy_window(tick: Duration) -> usize {
    (BUSY_SPAN.as_secs_f64() / tick.as_secs_f64())
        .ceil()
        .max(1.0) as usize
}

#[cfg(test)]
impl Default for BusyTracker {
    fn default() -> Self {
        Self::new(busy_window(Duration::from_secs(1)))
    }
}

impl BusyTracker {
    pub fn new(window: usize) -> Self {
        Self {
            samples: HashMap::new(),
            window,
        }
    }

    pub fn update(&mut self, agents: &mut [Agent]) {
        let roots: HashSet<ProcKey> = agents.iter().map(Agent::key).collect();
        self.samples.retain(|root, _| roots.contains(root));
        for agent in agents {
            let window = self.samples.entry(agent.key()).or_default();
            if window.len() == self.window {
                window.pop_front();
            }
            // sampled with a reported status too, so the fallback has a full
            // window if the status goes away
            window.push_back(agent.cpu);
            let mean = cores(window.iter().sum::<f32>() / window.len() as f32);
            agent.cpu_busy = window.len() == self.window && mean > BUSY_CORES;
        }
    }
}

/// Clock ticks per second in `/proc/<pid>/stat`, USER_HZ. The kernel fixes
/// it at 100 for userspace on x86 and arm.
const USER_HZ: f64 = 100.0;

/// Tree cpu from /proc clock ticks, which sysinfo misses for a child that
/// starts and exits between ticks: its time moves into the cutime of the
/// tree member that reaps it, so the tree total carries it over.
#[derive(Default)]
pub struct TreeCpu {
    /// (root pid, start time) -> its last whole read.
    prev: HashMap<ProcKey, TreeTicks>,
}

#[derive(Clone, Copy)]
struct TreeTicks {
    ticks: u64,
    at: Instant,
    /// The cpu last computed from a change in ticks; None before the first.
    cpu: Option<f32>,
}

impl TreeCpu {
    /// Sets each agent's cpu from the change in its tree ticks since the last
    /// whole read. A read that can't be used holds the last value, or
    /// sysinfo's sum before the first: one with a member that can't be read,
    /// or one whose ticks fell because a member left the tree with them.
    pub fn update(&mut self, agents: &mut [Agent], now: Instant, host: &impl Host) {
        let roots: HashSet<ProcKey> = agents.iter().map(Agent::key).collect();
        self.prev.retain(|root, _| roots.contains(root));
        for agent in agents {
            // Parents come before their children, so a child reaped between
            // the two reads is in neither; such a read is None and leaves the
            // last whole one to diff the next against.
            let ticks = agent
                .procs
                .iter()
                .map(|p| Some(host.stat(p.pid)?.cpu))
                .sum::<Option<u64>>();
            let last = self.prev.get(&agent.key()).copied();
            let fresh = match (ticks, last) {
                (Some(ticks), Some(last)) if ticks >= last.ticks => {
                    let span = now.saturating_duration_since(last.at).as_secs_f64();
                    let used = (ticks - last.ticks) as f64 / USER_HZ;
                    (span > 0.0).then(|| (used / span * 100.0) as f32)
                }
                _ => None,
            };
            let cpu = fresh.or(last.and_then(|l| l.cpu));
            if let Some(cpu) = cpu {
                agent.cpu = cpu;
            }
            if let Some(ticks) = ticks {
                self.prev.insert(
                    agent.key(),
                    TreeTicks {
                        ticks,
                        at: now,
                        cpu,
                    },
                );
            }
        }
    }
}

/// Fills agents and orphans from a process snapshot each tick, keeping the
/// state that spans ticks.
pub struct Sessions<H = ProcHost> {
    host: H,
    home: Option<PathBuf>,
    /// See [`claude::config`].
    claude: Option<PathBuf>,
    copilot: Option<Copilot>,
    /// Names added with `--agent`, see [`scan`].
    extra: Vec<&'static str>,
    cpu: TreeCpu,
    busy: BusyTracker,
    tracker: OrphanTracker,
    env: EnvOrphans,
}

impl<H: Host> Sessions<H> {
    pub fn new(
        home: Option<PathBuf>,
        claude: Option<PathBuf>,
        copilot: Option<PathBuf>,
        extra: Vec<&'static str>,
        tick: Duration,
        host: H,
    ) -> Self {
        Self {
            host,
            home,
            claude,
            copilot: copilot.map(Copilot::new),
            extra,
            cpu: TreeCpu::default(),
            busy: BusyTracker::new(busy_window(tick)),
            tracker: OrphanTracker::default(),
            env: EnvOrphans::new(Pid::from_u32(std::process::id())),
        }
    }

    /// `at` times the cpu reads, `now` the subagent files.
    pub fn observe(
        &mut self,
        procs: &HashMap<Pid, ProcInfo>,
        at: Instant,
        now: SystemTime,
    ) -> (Vec<Agent>, Vec<Orphan>) {
        let (home, claude) = (self.home.as_deref(), self.claude.as_deref());
        let mut agents = scan(procs, home, &self.extra, claude, &self.host);
        // before the subagent reads, so fewer members exit since the snapshot
        self.cpu.update(&mut agents, at, &self.host);
        if let Some(claude) = claude {
            for agent in &mut agents {
                if let Some(id) = &agent.session_id {
                    let cwd = procs[&agent.root().pid].cwd.as_deref();
                    agent.subagents = claude::running_subagents(claude, cwd, id, now, &self.host);
                }
            }
        }
        if let Some(copilot) = &mut self.copilot {
            copilot.update(&mut agents, now, &self.host);
        }
        // after TreeCpu: busy averages its cpu
        self.busy.update(&mut agents);
        let orphans = merge(
            self.tracker.update(procs, &agents),
            self.env
                .update(procs, &agents, home, &self.extra, &self.host),
        );
        (agents, orphans)
    }
}

/// Processes for tests in other modules.
#[cfg(test)]
pub mod fixture {
    use super::*;

    /// `cmd` split on spaces; named after its first word.
    pub fn proc(pid: u32, parent: u32, start: u64, cmd: &str) -> (Pid, ProcInfo) {
        let cmd: Vec<OsString> = cmd.split(' ').map(OsString::from).collect();
        let info = ProcInfo {
            pid: Pid::from_u32(pid),
            parent: Some(Pid::from_u32(parent)),
            start,
            name: cmd[0].clone(),
            cmd,
            cpu: 0.0,
            mem: 0,
            cwd: None,
        };
        (info.pid, info)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::proc;
    use super::*;
    use crate::claude::fixture;
    use crate::host::{MemHost, Stat};

    fn kind(cmd: &str) -> Option<&'static str> {
        let cmd: Vec<OsString> = cmd.split(' ').map(OsString::from).collect();
        agent_kind(OsStr::new(""), &cmd, &[])
    }

    fn in_dir((pid, mut info): (Pid, ProcInfo), cwd: &str) -> (Pid, ProcInfo) {
        info.cwd = Some(PathBuf::from(cwd));
        (pid, info)
    }

    fn home() -> Option<&'static Path> {
        Some(Path::new("/home/u"))
    }

    fn pids(orphans: &[Orphan]) -> Vec<u32> {
        orphans.iter().map(|o| o.pid.as_u32()).collect()
    }

    #[test]
    fn direct_binary() {
        assert_eq!(kind("/home/u/.local/bin/claude --resume"), Some("claude"));
        assert_eq!(kind("bash"), None);
    }

    #[test]
    fn script_under_runtime() {
        assert_eq!(kind("node /usr/bin/codex"), Some("codex"));
        assert_eq!(kind("bun run opencode"), Some("opencode"));
        assert_eq!(kind("python script.py"), None);
    }

    #[test]
    fn extra_agent_as_binary_and_script() {
        let extra_kind = |cmd: &str| {
            let cmd: Vec<OsString> = cmd.split(' ').map(OsString::from).collect();
            agent_kind(OsStr::new(""), &cmd, &["goose"])
        };
        assert_eq!(extra_kind("goose"), Some("goose"));
        assert_eq!(extra_kind("node /x/goose"), Some("goose"));
        assert_eq!(kind("goose"), None);
    }

    #[test]
    fn busy_window_spans_five_seconds() {
        assert_eq!(busy_window(Duration::from_millis(500)), 10);
        assert_eq!(busy_window(Duration::from_secs(1)), 5);
        assert_eq!(busy_window(Duration::from_secs(10)), 1);
    }

    #[test]
    fn name_when_cmd_is_empty() {
        assert_eq!(agent_kind(OsStr::new("claude"), &[], &[]), Some("claude"));
    }

    // aaf6466
    #[test]
    fn versioned_runtime_and_flags() {
        assert_eq!(kind("python3.12 -m aider"), Some("aider"));
        assert_eq!(kind("node --no-warnings /usr/bin/gemini"), Some("gemini"));
        assert_eq!(kind("python3.12 -X dev -m aider"), Some("aider"));
    }

    // 89a7f15
    #[test]
    fn cmd_wins_over_stale_name() {
        let cmd = [OsString::from("claude")];
        assert_eq!(agent_kind(OsStr::new("node"), &cmd, &[]), Some("claude"));
        assert_eq!(display_name(OsStr::new("node"), &cmd), "claude");
    }

    // 81e6388
    #[test]
    fn agent_name_in_script_arguments() {
        assert_eq!(kind("python -m pytest tests/gemini"), None);
        assert_eq!(kind("node server.js --model claude"), None);
    }

    #[test]
    fn nested_agent_joins_parent_tree() {
        let procs = HashMap::from([
            proc(10, 1, 100, "claude"),
            proc(11, 10, 101, "bash"),
            proc(12, 11, 102, "codex"),
        ]);
        let agents = scan(&procs, home(), &[], None, &MemHost::default());
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].kind, "claude");
        let tree: Vec<(u32, usize)> = agents[0]
            .procs
            .iter()
            .map(|p| (p.pid.as_u32(), p.depth))
            .collect();
        assert_eq!(tree, [(10, 0), (11, 1), (12, 2)]);
    }

    #[test]
    fn parent_cycle_ends_the_walk() {
        // 200 exited and its pid went to a child of 100 mid-read; 500 and
        // 600 did the same without an agent
        let procs = HashMap::from([
            proc(100, 200, 100, "claude"),
            proc(200, 100, 200, "bash"),
            proc(300, 200, 300, "vite"),
            proc(500, 600, 500, "bash"),
            proc(600, 500, 600, "bash"),
            proc(700, 600, 700, "vite"),
        ]);
        let agents = scan(&procs, home(), &[], None, &MemHost::default());
        let tree: Vec<u32> = agents[0].procs.iter().map(|p| p.pid.as_u32()).collect();
        assert_eq!(tree, [100, 200, 300]);
        assert_eq!(pids(&env_orphans(&procs, &[700], 400)), [700]);
    }

    #[test]
    fn sessions_keep_start_order_as_cpu_changes() {
        let busy = |(pid, mut info): (Pid, ProcInfo), cpu| {
            info.cpu = cpu;
            (pid, info)
        };
        let roots = |procs: HashMap<Pid, ProcInfo>| -> Vec<u32> {
            scan(&procs, home(), &[], None, &MemHost::default())
                .iter()
                .map(|a| a.root().pid.as_u32())
                .collect()
        };
        // pid 5 started last, so a reused low pid does not move it up
        let tick = |a, b| {
            HashMap::from([
                busy(proc(20, 1, 100, "claude"), a),
                busy(proc(10, 1, 200, "claude"), b),
                proc(5, 1, 300, "codex"),
            ])
        };
        assert_eq!(roots(tick(0.0, 50.0)), [20, 10, 5]);
        assert_eq!(roots(tick(50.0, 0.0)), [20, 10, 5]);
    }

    #[test]
    fn sessions_named_after_root_cwd() {
        let procs = HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), "/home/u/code/a"),
            in_dir(proc(11, 10, 101, "bash"), "/tmp"),
            in_dir(proc(20, 1, 200, "claude"), "/home/u/code/b"),
            proc(30, 1, 300, "codex"),
        ]);
        let projects: Vec<String> = scan(&procs, home(), &[], None, &MemHost::default())
            .into_iter()
            .map(|a| a.project)
            .collect();
        assert_eq!(projects, ["a", "b", "?"]);
    }

    #[test]
    fn child_left_behind_is_orphan() {
        let mut tracker = OrphanTracker::default();
        let procs = HashMap::from([proc(10, 1, 100, "claude"), proc(11, 10, 101, "vite")]);
        assert!(
            tracker
                .update(
                    &procs,
                    &scan(&procs, home(), &[], None, &MemHost::default())
                )
                .is_empty()
        );

        let procs = HashMap::from([proc(11, 1, 101, "vite")]);
        let orphans = tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );
        assert_eq!(pids(&orphans), [11]);
        assert_eq!(orphans[0].from.to_string(), "claude/?");
    }

    #[test]
    fn orphan_keeps_project_after_agent_exits() {
        let mut tracker = OrphanTracker::default();
        let procs = HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), "/home/u/code/a"),
            proc(11, 10, 101, "vite"),
        ]);
        tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );

        let procs = HashMap::from([proc(11, 1, 101, "vite")]);
        let orphans = tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );
        assert_eq!(orphans[0].from.to_string(), "claude/a");
    }

    #[test]
    fn reused_pid_is_not_orphan() {
        let mut tracker = OrphanTracker::default();
        let procs = HashMap::from([proc(10, 1, 100, "claude"), proc(11, 10, 101, "vite")]);
        tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );

        let procs = HashMap::from([proc(11, 1, 500, "vite")]);
        assert!(
            tracker
                .update(
                    &procs,
                    &scan(&procs, home(), &[], None, &MemHost::default())
                )
                .is_empty()
        );
    }

    // b4a0036
    #[test]
    fn nested_agent_after_parent_exit_is_root() {
        let mut tracker = OrphanTracker::default();
        let procs = HashMap::from([
            proc(10, 1, 100, "claude"),
            proc(11, 10, 101, "bash"),
            proc(12, 11, 102, "codex"),
        ]);
        tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );

        let procs = HashMap::from([proc(11, 1, 101, "bash"), proc(12, 11, 102, "codex")]);
        let agents = scan(&procs, home(), &[], None, &MemHost::default());
        assert_eq!(agents[0].root().pid.as_u32(), 12);
        assert_eq!(pids(&tracker.update(&procs, &agents)), [11]);
    }

    fn environ(vars: &[&str]) -> Vec<u8> {
        vars.join("\0").into_bytes()
    }

    /// Env orphans when `marked` pids carry `CLAUDE_PID=agent`; hum runs as
    /// pid 99.
    fn env_orphans(procs: &HashMap<Pid, ProcInfo>, marked: &[u32], agent: u32) -> Vec<Orphan> {
        let mut env = EnvOrphans::new(Pid::from_u32(99));
        let var = format!("CLAUDE_PID={agent}");
        let host = MemHost {
            environs: marked
                .iter()
                .map(|&pid| (Pid::from_u32(pid), environ(&["PATH=/bin", &var])))
                .collect(),
            ..MemHost::default()
        };
        env.update(
            procs,
            &scan(procs, home(), &[], None, &MemHost::default()),
            home(),
            &[],
            &host,
        )
    }

    #[test]
    fn marker_names_agent_pid() {
        let pid = Some(("claude", Pid::from_u32(965)));
        assert_eq!(marker(&environ(&["A=1", "CLAUDE_PID=965", "B=2"])), pid);
        assert_eq!(marker(&environ(&["CLAUDECODE=1"])), None);
        assert_eq!(marker(&environ(&["CLAUDE_PID=x"])), None);
        assert_eq!(marker(b""), None);
    }

    #[test]
    fn marked_process_outside_tree_is_orphan() {
        let procs = HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), "/home/u/code/a"),
            proc(11, 1, 101, "tail"),
        ]);
        let orphans = env_orphans(&procs, &[11], 10);
        assert_eq!(pids(&orphans), [11]);
        assert_eq!(orphans[0].from.to_string(), "claude/a");
    }

    #[test]
    fn marked_process_of_closed_session_is_unknown() {
        let procs = HashMap::from([proc(11, 1, 101, "tail")]);
        assert_eq!(env_orphans(&procs, &[11], 10)[0].from.project, None);
    }

    #[test]
    fn reused_agent_pid_does_not_name_project() {
        // pid 10 now runs something else, or a claude started later
        for procs in [
            HashMap::from([
                in_dir(proc(10, 1, 100, "bash"), "/a"),
                proc(11, 1, 101, "tail"),
            ]),
            HashMap::from([
                in_dir(proc(10, 1, 200, "claude"), "/a"),
                proc(11, 1, 101, "tail"),
            ]),
        ] {
            assert_eq!(env_orphans(&procs, &[11], 10)[0].from.project, None);
        }
    }

    #[test]
    fn marked_hum_tree_and_roots_are_not_orphans() {
        let procs = HashMap::from([
            proc(10, 1, 100, "claude"),
            proc(11, 10, 101, "bash"),
            proc(20, 1, 200, "claude"),
            proc(99, 11, 199, "hum"),
        ]);
        assert!(env_orphans(&procs, &[11, 20, 99], 10).is_empty());
    }

    #[test]
    fn marked_child_of_unrecognised_claude_is_not_orphan() {
        let procs = HashMap::from([proc(20, 1, 200, "node cli.js"), proc(21, 20, 201, "bash")]);
        assert!(env_orphans(&procs, &[21], 20).is_empty());
    }

    #[test]
    fn unmarked_processes_are_not_orphans() {
        let procs = HashMap::from([proc(11, 1, 101, "tail")]);
        assert!(env_orphans(&procs, &[], 10).is_empty());
    }

    #[test]
    fn environ_read_once_per_process() {
        let mut env = EnvOrphans::new(Pid::from_u32(99));
        // 12 is another user's process, so its environ is unreadable
        let host = MemHost {
            environs: HashMap::from([(Pid::from_u32(11), environ(&["CLAUDE_PID=10"]))]),
            ..MemHost::default()
        };
        let tick = |env: &mut EnvOrphans, procs: &HashMap<Pid, ProcInfo>| {
            let agents = scan(procs, home(), &[], None, &MemHost::default());
            env.update(procs, &agents, home(), &[], &host);
        };
        let procs = HashMap::from([
            proc(10, 1, 100, "claude"),
            proc(11, 10, 101, "bash"),
            proc(12, 1, 102, "sshd"),
        ]);
        tick(&mut env, &procs);
        tick(&mut env, &procs);
        // 11 leaves the tree, 12 is a new process on a reused pid
        let procs = HashMap::from([proc(11, 1, 101, "bash"), proc(12, 1, 500, "tail")]);
        tick(&mut env, &procs);
        tick(&mut env, &procs);
        let mut reads: Vec<u32> = host
            .reads
            .borrow()
            .iter()
            .filter(|&&(file, _)| file == "environ")
            .map(|&(_, pid)| pid)
            .collect();
        reads.sort_unstable();
        assert_eq!(reads, [11, 12, 12]);
    }

    #[test]
    fn tracked_orphan_wins_merge() {
        let orphan = |pid: u32, project: Option<&str>| Orphan {
            pid: Pid::from_u32(pid),
            name: "tail".into(),
            from: Label {
                kind: "claude",
                project: project.map(Into::into),
                session: None,
            },
            start: 0,
            cpu: 0.0,
            mem: 0,
        };
        let merged = merge(
            vec![orphan(20, Some("a"))],
            vec![orphan(30, None), orphan(20, None), orphan(10, None)],
        );
        assert_eq!(pids(&merged), [10, 20, 30]);
        assert_eq!(merged[1].from.project.as_deref(), Some("a"));
    }

    #[test]
    fn port_owner_matches_pid_and_start() {
        let mut tracker = OrphanTracker::default();
        let procs = HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), HUM),
            proc(11, 10, 101, "vite"),
            proc(12, 10, 102, "tail"),
        ]);
        tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );
        let mut procs = procs;
        procs.extend([proc(12, 1, 102, "tail")]);
        let agents = scan(&procs, home(), &[], None, &MemHost::default());
        let orphans = tracker.update(&procs, &agents);

        let owner = |pid, start| owner(&agents, &orphans, Pid::from_u32(pid), start);
        let tag = |pid, start| owner(pid, start).map(|o| o.to_string());
        assert_eq!(tag(11, 101).as_deref(), Some("claude/hum"));
        assert_eq!(tag(12, 102).as_deref(), Some("orphan:claude/hum"));
        // a column narrower than `orphan:` cuts it too
        assert_eq!(owner(12, 102).unwrap().fit(5), "orph…");
        // the pids were reused by processes started later
        assert_eq!(owner(11, 500), None);
        assert_eq!(owner(12, 500), None);
    }

    /// One claude session at `pid` whose tree uses `cores`.
    fn session(pid: u32, start: u64, cores: f32) -> Vec<Agent> {
        let (pid, mut info) = proc(pid, 1, start, "claude");
        info.cpu = cores * 100.0;
        scan(
            &HashMap::from([(pid, info)]),
            home(),
            &[],
            None,
            &MemHost::default(),
        )
    }

    const WINDOW: usize = 5;

    /// Feeds `ticks` samples of `cores` and returns whether the last one
    /// called the session busy.
    fn busy_after(busy: &mut BusyTracker, ticks: usize, cores: f32) -> bool {
        let mut agents = Vec::new();
        for _ in 0..ticks {
            agents = session(10, 100, cores);
            busy.update(&mut agents);
        }
        agents[0].busy()
    }

    #[test]
    fn new_session_idle_until_window_fills() {
        let mut busy = BusyTracker::new(WINDOW);
        assert!(!busy_after(&mut busy, WINDOW - 1, 1.0));
        assert!(busy_after(&mut busy, 1, 1.0));
    }

    #[test]
    fn quiet_session_turns_idle_within_window() {
        let mut busy = BusyTracker::new(WINDOW);
        assert!(busy_after(&mut busy, WINDOW, 1.0));
        assert!(!busy_after(&mut busy, WINDOW, 0.0));
        assert!(!busy_after(&mut busy, WINDOW, BUSY_CORES));
    }

    #[test]
    fn exited_session_drops_history() {
        let mut busy = BusyTracker::new(WINDOW);
        busy_after(&mut busy, WINDOW, 1.0);
        busy.update(&mut []);
        assert!(busy.samples.is_empty());
    }

    #[test]
    fn reused_pid_starts_fresh() {
        let mut busy = BusyTracker::new(WINDOW);
        busy_after(&mut busy, WINDOW, 1.0);
        let mut agents = session(10, 500, 1.0);
        busy.update(&mut agents);
        assert!(!agents[0].busy());
    }

    #[test]
    fn reaped_child_time_reads_on_parent() {
        // the inner sh runs until its own stat reads 20 ticks; the outer one
        // reaps it between its two reads of its stat
        let burn = "while :; do set -- $(cat /proc/$$/stat); \
            [ $((${14} + ${15} + ${16} + ${17})) -ge 20 ] && break; done";
        let script = ["cat /proc/$$/stat; sh -c '", burn, "'; cat /proc/$$/stat"].concat();
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let ticks: Vec<Option<u64>> = out.lines().map(|l| Some(Stat::parse(l)?.cpu)).collect();
        let [Some(before), Some(after)] = ticks[..] else {
            panic!("{out}");
        };
        assert!(after >= before + 20, "{ticks:?}");
    }

    /// `secs` after an instant fixed for the test run.
    fn after(secs: u64) -> Instant {
        static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        *START + Duration::from_secs(secs)
    }

    /// claude 10 at 0.2 cores in sysinfo with children `kids`, updated at
    /// [`after`] `secs` with each pid's clock ticks from `ticks`. Returns the
    /// tree's cores.
    fn tree_cores(cpu: &mut TreeCpu, kids: &[u32], secs: u64, ticks: &[(u32, u64)]) -> f32 {
        let (pid, mut root) = proc(10, 1, 100, "claude");
        root.cpu = 20.0;
        let procs = std::iter::once((pid, root))
            .chain(kids.iter().map(|&k| proc(k, 10, 100, "sh")))
            .collect();
        let mut agents = scan(&procs, home(), &[], None, &MemHost::default());
        let mut host = MemHost::default();
        for &(pid, t) in ticks {
            host.cpu(pid, t);
        }
        cpu.update(&mut agents, after(secs), &host);
        cores(agents[0].cpu)
    }

    #[test]
    fn child_exited_between_ticks_counts() {
        let mut cpu = TreeCpu::default();
        assert_eq!(tree_cores(&mut cpu, &[11], 0, &[(10, 100), (11, 50)]), 0.2);
        // 11 ran 70 more ticks and exited, and a child that came and went
        // between ticks ran 80; 10 reaped both
        let reaped = 50 + 70 + 80;
        assert_eq!(tree_cores(&mut cpu, &[], 2, &[(10, 100 + reaped)]), 0.75);
    }

    #[test]
    fn child_reaped_between_reads_holds_last_value() {
        let mut cpu = TreeCpu::default();
        tree_cores(&mut cpu, &[11], 0, &[(10, 100), (11, 6000)]);
        assert_eq!(
            tree_cores(&mut cpu, &[11], 1, &[(10, 150), (11, 6000)]),
            0.5
        );
        // 10 was read before it reaped 11, and 11 was gone when read
        assert_eq!(tree_cores(&mut cpu, &[11], 2, &[(10, 150)]), 0.5);
        // diffed against the read at 1
        let reaped = 6000 + 50;
        assert_eq!(
            tree_cores(&mut cpu, &[], 3, &[(10, 150 + reaped + 150)]),
            1.0
        );
    }

    #[test]
    fn member_leaving_tree_holds_last_value() {
        let mut cpu = TreeCpu::default();
        tree_cores(&mut cpu, &[11], 0, &[(10, 100), (11, 500)]);
        assert_eq!(tree_cores(&mut cpu, &[11], 1, &[(10, 150), (11, 550)]), 1.0);
        // 11 was reparented away and took its ticks along
        assert_eq!(tree_cores(&mut cpu, &[], 2, &[(10, 160)]), 1.0);
        assert_eq!(tree_cores(&mut cpu, &[], 3, &[(10, 210)]), 0.5);
    }

    #[test]
    fn tree_cpu_without_previous_ticks_keeps_sysinfo() {
        let mut cpu = TreeCpu::default();
        let mut agents = session(10, 100, 0.4);
        let mut host = MemHost::default();
        host.cpu(10, 1000);
        cpu.update(&mut agents, after(5), &host);
        assert_eq!(agents[0].cpu, agents[0].procs[0].cpu);
        cpu.update(&mut [], after(2), &MemHost::default());
        assert!(cpu.prev.is_empty());
    }

    /// A claude session in /home/u/code/hum at `cores`, whose session file
    /// reports `busy`.
    fn reporting(cores: f32, busy: Option<bool>) -> Vec<Agent> {
        let (pid, mut info) = in_dir(proc(10, 1, 100, "claude"), HUM);
        info.cpu = cores * 100.0;
        let file = SessionFile { busy, ..at(HUM) };
        scan(
            &HashMap::from([(pid, info)]),
            home(),
            &[],
            claude(),
            &files(&[(10, file)]),
        )
    }

    #[test]
    fn reported_status_beats_tree_cpu() {
        let mut busy = BusyTracker::new(WINDOW);
        // mid-turn, waiting on the API below BUSY_CORES on every tick
        for _ in 0..2 * WINDOW {
            let mut agents = reporting(0.01, Some(true));
            busy.update(&mut agents);
            assert!(agents[0].busy());
        }
        // a dev server spinning under a session at its prompt
        let mut agents = reporting(1.0, Some(false));
        busy.update(&mut agents);
        assert!(!agents[0].busy());
    }

    #[test]
    fn unreported_status_falls_back_to_cpu() {
        let mut busy = BusyTracker::new(WINDOW);
        let mut agents = Vec::new();
        for _ in 0..WINDOW {
            agents = reporting(1.0, None);
            busy.update(&mut agents);
        }
        assert_eq!(agents[0].reported, None);
        assert!(agents[0].busy());
    }

    #[test]
    fn only_claude_reads_a_status() {
        let (pid, info) = in_dir(proc(10, 1, 100, "codex"), HUM);
        let file = SessionFile {
            busy: Some(true),
            ..at(HUM)
        };
        let agents = scan(
            &HashMap::from([(pid, info)]),
            home(),
            &[],
            claude(),
            &files(&[(10, file)]),
        );
        assert_eq!(agents[0].reported, None);
    }

    /// The config dir [`files`] writes to.
    fn claude() -> Option<&'static Path> {
        Some(Path::new(fixture::CONFIG))
    }

    /// A host holding a session file per pid.
    fn files(files: &[(u32, SessionFile)]) -> MemHost {
        let mut host = MemHost::default();
        for (pid, file) in files {
            let path = format!("{}/sessions/{pid}.json", fixture::CONFIG);
            host.file(path, &file.json(), fixture::now());
        }
        host
    }

    /// A session file naming only `cwd`.
    fn at(cwd: &str) -> SessionFile {
        SessionFile {
            cwd: Some(PathBuf::from(cwd)),
            ..SessionFile::default()
        }
    }

    /// A session file at `cwd` with a name the user or Claude Code gave.
    fn given(name: &str, cwd: &str) -> SessionFile {
        SessionFile {
            name: Some(Name::Given(name.into())),
            ..at(cwd)
        }
    }

    fn derived(name: &str, cwd: &str) -> SessionFile {
        SessionFile {
            name: Some(Name::Derived(name.into())),
            ..at(cwd)
        }
    }

    /// Three claude sessions in /home/u/code/hum, started in pid order.
    fn hum_trio() -> HashMap<Pid, ProcInfo> {
        HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), "/home/u/code/hum"),
            in_dir(proc(20, 1, 200, "claude"), "/home/u/code/hum"),
            in_dir(proc(30, 1, 300, "claude"), "/home/u/code/hum"),
        ])
    }

    /// Labels by root pid.
    fn labels(agents: &[Agent]) -> Vec<String> {
        let mut agents: Vec<&Agent> = agents.iter().collect();
        agents.sort_by_key(|a| a.root().pid);
        agents.iter().map(|a| a.label().to_string()).collect()
    }

    const HUM: &str = "/home/u/code/hum";

    #[test]
    fn unique_project_has_no_session() {
        let procs = HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), "/home/u/code/a"),
            in_dir(proc(20, 1, 200, "codex"), "/home/u/code/a"),
        ]);
        let gate = given("gate", "/home/u/code/a");
        let agents = scan(&procs, home(), &[], claude(), &files(&[(10, gate)]));
        assert_eq!(labels(&agents), ["claude/a", "codex/a"]);
    }

    #[test]
    fn shared_project_takes_given_names() {
        let agents = scan(
            &hum_trio(),
            home(),
            &[],
            claude(),
            &files(&[
                (10, given("gate", HUM)),
                (20, given("exec", HUM)),
                (30, given("watch", HUM)),
            ]),
        );
        assert_eq!(
            labels(&agents),
            ["claude/hum·gate", "claude/hum·exec", "claude/hum·watch"]
        );
    }

    #[test]
    fn argv_name_then_derived_name() {
        let mut procs = hum_trio();
        procs.get_mut(&Pid::from_u32(10)).unwrap().cmd =
            ["claude", "--name", "gate"].map(OsString::from).to_vec();
        procs.get_mut(&Pid::from_u32(20)).unwrap().cmd =
            ["claude", "--name=exec"].map(OsString::from).to_vec();
        // argv wins over a derived name
        let agents = scan(
            &procs,
            home(),
            &[],
            claude(),
            &files(&[
                (10, derived("hum-x", HUM)),
                (30, derived("hum-fix-ci", HUM)),
            ]),
        );
        assert_eq!(
            labels(&agents),
            ["claude/hum·gate", "claude/hum·exec", "claude/hum·fix-ci"]
        );
    }

    #[test]
    fn missing_or_empty_file_falls_back_to_rank() {
        let empty = SessionFile::default();
        let agents = scan(
            &hum_trio(),
            home(),
            &[],
            claude(),
            &files(&[(20, given("gate", HUM)), (30, empty)]),
        );
        assert_eq!(
            labels(&agents),
            ["claude/hum·1", "claude/hum·gate", "claude/hum·3"]
        );
    }

    #[test]
    fn rank_follows_start_time_not_pid() {
        let mut procs = hum_trio();
        procs.get_mut(&Pid::from_u32(10)).unwrap().start = 400;
        let agents = scan(&procs, home(), &[], None, &MemHost::default());
        assert_eq!(
            labels(&agents),
            ["claude/hum·3", "claude/hum·1", "claude/hum·2"]
        );
    }

    #[test]
    fn duplicate_names_fall_back_to_rank() {
        let gate = given("gate", HUM);
        let agents = scan(
            &hum_trio(),
            home(),
            &[],
            claude(),
            &files(&[(10, gate.clone()), (20, gate), (30, given("watch", HUM))]),
        );
        assert_eq!(
            labels(&agents),
            ["claude/hum·1", "claude/hum·2", "claude/hum·watch"]
        );
    }

    #[test]
    fn file_of_other_cwd_is_ignored() {
        // pid 10's file is left from an earlier session in another dir
        let stale = given("gate", "/home/u/code/other");
        let agents = scan(&hum_trio(), home(), &[], claude(), &files(&[(10, stale)]));
        assert_eq!(labels(&agents)[0], "claude/hum·1");
    }

    #[test]
    fn unnamed_file_falls_through_to_argv() {
        let mut procs = hum_trio();
        procs.get_mut(&Pid::from_u32(10)).unwrap().cmd =
            ["claude", "--name", "gate"].map(OsString::from).to_vec();
        let agents = scan(
            &procs,
            home(),
            &[],
            claude(),
            &files(&[(10, at(HUM)), (20, at(HUM))]),
        );
        assert_eq!(
            labels(&agents),
            ["claude/hum·gate", "claude/hum·2", "claude/hum·3"]
        );
    }

    #[test]
    fn name_matching_a_rank_falls_back_to_rank() {
        // `hum-3` derives to `3`, which pid 30 gets as its rank
        let agents = scan(
            &hum_trio(),
            home(),
            &[],
            claude(),
            &files(&[(10, derived("hum-3", HUM))]),
        );
        assert_eq!(
            labels(&agents),
            ["claude/hum·1", "claude/hum·2", "claude/hum·3"]
        );
        let agents = scan(
            &hum_trio(),
            home(),
            &[],
            claude(),
            &files(&[(10, derived("hum-33", HUM))]),
        );
        assert_eq!(labels(&agents)[0], "claude/hum·33");
    }

    #[test]
    fn argv_name_skips_a_flag() {
        let argv = |a: &[&str]| argv_name(&a.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(argv(&["claude", "--name", "gate"]).as_deref(), Some("gate"));
        assert_eq!(argv(&["claude", "--name", "-p"]), None);
        assert_eq!(argv(&["claude", "--name"]), None);
    }

    #[test]
    fn env_orphan_takes_root_session_name() {
        let mut procs = hum_trio();
        procs.extend([proc(11, 1, 101, "tail")]);
        let agents = scan(
            &procs,
            home(),
            &[],
            claude(),
            &files(&[(10, given("gate", HUM))]),
        );
        let mut env = EnvOrphans::new(Pid::from_u32(99));
        let host = MemHost {
            environs: HashMap::from([(Pid::from_u32(11), environ(&["CLAUDE_PID=10"]))]),
            ..MemHost::default()
        };
        let orphans = env.update(&procs, &agents, home(), &[], &host);
        assert_eq!(orphans[0].from.to_string(), "claude/hum·gate");
    }

    #[test]
    fn tracked_orphan_keeps_session_name() {
        let mut tracker = OrphanTracker::default();
        let mut procs = hum_trio();
        procs.extend([proc(21, 20, 201, "vite")]);
        let agents = scan(
            &procs,
            home(),
            &[],
            claude(),
            &files(&[(20, given("exec", HUM))]),
        );
        tracker.update(&procs, &agents);

        procs.remove(&Pid::from_u32(20));
        procs.extend([proc(21, 1, 201, "vite")]);
        let orphans = tracker.update(
            &procs,
            &scan(&procs, home(), &[], None, &MemHost::default()),
        );
        assert_eq!(orphans[0].from.to_string(), "claude/hum·exec");
    }

    #[test]
    fn sessions_across_ticks_on_the_memory_host() {
        let mut host = MemHost::default();
        let file = r#"{"cwd":"/x/hum","sessionId":"5e55","status":"idle","procStart":100}"#;
        host.file(
            format!("{}/sessions/10.json", fixture::CONFIG),
            file,
            fixture::now(),
        );
        fixture::subagents(&mut host, &[("a1", r#"{"agentType":"Explore"}"#, 0)]);
        host.stats.insert(
            Pid::from_u32(10),
            Stat {
                start: 100,
                cpu: 1000,
            },
        );
        host.cpu(11, 500);
        let mut sessions = Sessions::new(
            home().map(Path::to_path_buf),
            claude().map(Path::to_path_buf),
            None,
            Vec::new(),
            Duration::from_secs(1),
            host,
        );
        let procs = HashMap::from([
            in_dir(proc(10, 1, 100, "claude"), "/x/hum"),
            proc(11, 10, 101, "sh"),
        ]);
        let tick = |sessions: &mut Sessions<MemHost>, procs, secs, wall| {
            let wall = fixture::now() + Duration::from_secs(wall);
            sessions.observe(procs, after(secs), wall).0
        };

        // idle at the prompt, but a subagent runs
        let agents = tick(&mut sessions, &procs, 0, 0);
        assert_eq!(agents[0].label().to_string(), "claude/hum");
        assert_eq!(agents[0].reported, Some(false));
        assert_eq!(agents[0].subagents.len(), 1);
        assert!(agents[0].busy());

        // the tree ran 50 ticks in a second
        sessions.host.cpu(10, 1030);
        sessions.host.cpu(11, 520);
        let agents = tick(&mut sessions, &procs, 1, 1);
        assert_eq!(cores(agents[0].cpu), 0.5);

        // the subagent's transcript has gone quiet
        let agents = tick(&mut sessions, &procs, 2, 700);
        assert!(agents[0].subagents.is_empty());
        assert!(!agents[0].busy());

        // pid 10 now runs a later claude, so the file is not its own
        sessions
            .host
            .stats
            .get_mut(&Pid::from_u32(10))
            .unwrap()
            .start = 900;
        let procs = HashMap::from([in_dir(proc(10, 1, 900, "claude"), "/x/hum")]);
        let agents = tick(&mut sessions, &procs, 3, 701);
        assert_eq!(agents[0].reported, None);
        assert!(agents[0].subagents.is_empty());
    }

    #[test]
    fn busy_averages_tree_cpu_not_sysinfo() {
        let mut sessions = Sessions::new(
            home().map(Path::to_path_buf),
            None,
            None,
            Vec::new(),
            Duration::from_secs(1),
            MemHost::default(),
        );
        // sysinfo sees no cpu, the tree runs 1 core
        let procs = HashMap::from([proc(10, 1, 100, "claude")]);
        let mut agents = Vec::new();
        for secs in 0..6 {
            sessions.host.cpu(10, 100 * secs);
            agents = sessions.observe(&procs, after(secs), fixture::now()).0;
        }
        assert!(agents[0].cpu_busy);
    }

    #[test]
    fn project_is_cwd_basename() {
        assert_eq!(project(Some(Path::new("/home/u/code/hum")), home()), "hum");
        assert_eq!(project(Some(Path::new("/")), home()), "/");
    }

    #[test]
    fn project_at_home_is_tilde() {
        assert_eq!(project(Some(Path::new("/home/u")), home()), "~");
        assert_eq!(project(Some(Path::new("/home/u/")), home()), "~");
        assert_eq!(project(Some(Path::new("/home/u")), None), "u");
    }

    #[test]
    fn symlinked_home_resolves_to_target() {
        let dir = std::env::temp_dir().join(format!("hum-home-{}", std::process::id()));
        let real = dir.join("real");
        let link = dir.join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // temp_dir itself may sit behind a symlink.
        let expected = real.canonicalize().unwrap();
        let resolved = canonical_home(Some(link.into_os_string()));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(resolved, Some(expected));
    }

    #[test]
    fn unresolvable_home_kept_as_is() {
        let raw = OsString::from("/nonexistent/hum/home");
        assert_eq!(
            canonical_home(Some(raw)),
            Some(PathBuf::from("/nonexistent/hum/home"))
        );
        assert_eq!(canonical_home(None), None);
    }

    #[test]
    fn unreadable_cwd_is_question_mark() {
        assert_eq!(project(None, home()), "?");
    }

    #[test]
    fn deleted_cwd_keeps_suffix() {
        let cwd = Path::new("/home/u/code/old (deleted)");
        assert_eq!(project(Some(cwd), home()), "old (deleted)");
        let cwd = Path::new("/home/u (deleted)");
        assert_eq!(project(Some(cwd), home()), "u (deleted)");
    }
}
