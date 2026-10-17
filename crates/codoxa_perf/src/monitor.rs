//! What Codoxa and the programs it starts (extension runtimes, language
//! servers, terminals) cost: processor and memory, sampled a few times a second.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

/// Time between two samples.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
/// Samples kept for the history graph (two minutes).
const HISTORY: usize = 60;
/// Every this many samples, all processes are scanned again to find new
/// children; in between, only the known ones are refreshed.
const RESCAN_EVERY: usize = 10;
/// Processes listed: a terminal can start thousands.
const MAX_PROCESSES: usize = 200;

/// A process, as the details list it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessSample {
    pub pid: u32,
    /// What it is, in words: "Codoxa", "VS Code extension esbenp.prettier-vscode"…
    pub label: String,
    /// Share of the whole machine's processing power, in percent.
    pub cpu_percent: f32,
    /// Proportional memory on Linux (shared pages divided among the processes
    /// that share them, so a total is not inflated by what is mapped twice);
    /// resident memory elsewhere. In bytes.
    pub memory_bytes: u64,
}

/// One measurement of the whole tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sample {
    /// Share of the whole machine's processing power, in percent.
    pub cpu_percent: f32,
    pub memory_bytes: u64,
    /// Codoxa itself first, then by memory, biggest first.
    pub processes: Vec<ProcessSample>,
}

/// What the monitor knows about a process before it is described.
#[derive(Clone, Debug)]
pub struct RawProcess {
    pub pid: u32,
    pub parent: Option<u32>,
    pub name: String,
    pub cmd: Vec<String>,
    /// Percent of one core.
    pub cpu: f32,
    pub memory: u64,
    /// A thread of a process, not a process: Linux lists them with the
    /// processes, each with the memory of the whole process it belongs to, so
    /// counting them would multiply what a process uses by its threads.
    pub is_thread: bool,
}

/// The processes below `root`, root included, in no particular order. A cycle
/// in the table (a recycled pid) cannot loop.
pub fn descendants(table: &HashMap<u32, RawProcess>, root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for process in table.values().filter(|process| !process.is_thread) {
        if let Some(parent) = process.parent {
            children.entry(parent).or_default().push(process.pid);
        }
    }
    let mut found = vec![root];
    let mut seen: HashSet<u32> = HashSet::from([root]);
    let mut next = 0;
    while next < found.len() {
        let pid = found[next];
        next += 1;
        for child in children.get(&pid).into_iter().flatten() {
            if seen.insert(*child) {
                found.push(*child);
            }
        }
    }
    found
}

/// The last part of a path, on either kind of separator.
fn file_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
}

/// Longest label shown.
const MAX_LABEL: usize = 60;

/// Text made safe to show: no control characters, bounded.
fn tidy(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let mut shown: String = cleaned.chars().take(MAX_LABEL).collect();
    if cleaned.chars().count() > MAX_LABEL {
        shown.push('…');
    }
    shown
}

/// Script extensions worth naming ("node vtsls.js").
const SCRIPT_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "py", "rb", "sh", "jar", "pl"];

/// What a process is, from its name and command line. Arguments are the
/// person's business (tokens in a header, a file's name, a user and a host):
/// only the program is named, and the script it runs when that is plainly one.
pub fn describe(process: &RawProcess, is_editor: bool) -> String {
    if is_editor {
        return "Codoxa".to_string();
    }
    let arguments: Vec<&str> = process.cmd.iter().map(String::as_str).collect();
    // The runtime that runs one VS Code extension: `node …/runtimes/node/host.js <folder>`.
    if let Some(at) = arguments
        .iter()
        .position(|argument| argument.ends_with("/host.js"))
    {
        if arguments[at].contains("/runtimes/") {
            return match arguments.get(at + 1) {
                Some(folder) => tidy(&format!("VS Code extension {}", file_name(folder))),
                None => "VS Code extension runtime".to_string(),
            };
        }
    }
    if process.name.contains("native-osscode-lsp") {
        return "VS Code language server relay".to_string();
    }
    let program = tidy(&process.name);
    // `node server.js --stdio`: the first argument, when it is a script file
    // name (an extension we know, no spaces, no `:` or `@`).
    let script = arguments.get(1).copied().filter(|argument| {
        let name = file_name(argument);
        !argument.starts_with('-')
            && !name
                .chars()
                .any(|character| character.is_whitespace() || character == ':' || character == '@')
            && name
                .rsplit_once('.')
                .is_some_and(|(_, extension)| SCRIPT_EXTENSIONS.contains(&extension))
    });
    match script {
        Some(script) => tidy(&format!("{program} {}", file_name(script))),
        None => program,
    }
}

/// The sample of the tree below `root`, from a table of processes; none when
/// `root` is not in it (a system that does not say).
pub fn sample_from(table: &HashMap<u32, RawProcess>, root: u32, cores: usize) -> Option<Sample> {
    if !table.contains_key(&root) {
        return None;
    }
    let cores = cores.max(1) as f32;
    let mut processes: Vec<ProcessSample> = descendants(table, root)
        .into_iter()
        .filter_map(|pid| table.get(&pid))
        .map(|process| ProcessSample {
            pid: process.pid,
            label: describe(process, process.pid == root),
            cpu_percent: process.cpu / cores,
            memory_bytes: process.memory,
        })
        .collect();
    let cpu_percent = processes.iter().map(|process| process.cpu_percent).sum();
    let memory_bytes = processes.iter().map(|process| process.memory_bytes).sum();
    processes.sort_by(|a, b| {
        (b.pid == root)
            .cmp(&(a.pid == root))
            .then(b.memory_bytes.cmp(&a.memory_bytes))
    });
    processes.truncate(MAX_PROCESSES);
    Some(Sample {
        cpu_percent,
        memory_bytes,
        processes,
    })
}

/// Memory as people read it: `812 MB`, `1.4 GB`.
pub fn format_memory(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let megabytes = bytes as f64 / MB;
    if megabytes >= 1024.0 {
        format!("{:.1} GB", megabytes / 1024.0)
    } else {
        format!("{megabytes:.0} MB")
    }
}

pub fn format_cpu(percent: f32) -> String {
    if percent < 10.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

/// The `Pss:` line of a `/proc/PID/smaps_rollup`, in bytes.
pub fn parse_pss(rollup: &str) -> Option<u64> {
    let line = rollup.lines().find(|line| line.starts_with("Pss:"))?;
    let kilobytes: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kilobytes.checked_mul(1024)
}

/// What a process really costs, where the system says it (Linux).
#[cfg(target_os = "linux")]
fn proportional_memory(pid: u32) -> Option<u64> {
    parse_pss(&std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?)
}

#[cfg(not(target_os = "linux"))]
fn proportional_memory(_pid: u32) -> Option<u64> {
    None
}

/// Reads the processes below `root` from the system.
struct Reader {
    system: System,
    root: Pid,
    /// Pids of the last full scan.
    known: Vec<Pid>,
    ticks: usize,
    cores: usize,
}

impl Reader {
    fn new() -> Option<Self> {
        let root = sysinfo::get_current_pid().ok()?;
        let system = System::new_with_specifics(RefreshKind::nothing());
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        Some(Self {
            system,
            root,
            known: Vec::new(),
            ticks: 0,
            cores,
        })
    }

    fn kind() -> ProcessRefreshKind {
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_cmd(UpdateKind::OnlyIfNotSet)
    }

    fn sample(&mut self) -> Option<Sample> {
        let rescan = self.ticks.is_multiple_of(RESCAN_EVERY) || self.known.is_empty();
        self.ticks += 1;
        if rescan {
            self.system
                .refresh_processes_specifics(ProcessesToUpdate::All, true, Self::kind());
        } else {
            self.system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&self.known),
                true,
                Self::kind(),
            );
        }
        let mut table: HashMap<u32, RawProcess> = self
            .system
            .processes()
            .iter()
            .map(|(pid, process)| {
                (
                    pid.as_u32(),
                    RawProcess {
                        pid: pid.as_u32(),
                        parent: process.parent().map(Pid::as_u32),
                        name: process.name().to_string_lossy().into_owned(),
                        cmd: process
                            .cmd()
                            .iter()
                            .map(|argument| argument.to_string_lossy().into_owned())
                            .collect(),
                        cpu: process.cpu_usage(),
                        memory: process.memory(),
                        is_thread: process.thread_kind().is_some(),
                    },
                )
            })
            .collect();
        // Resident memory counts a page every process maps; the proportional
        // figure is what the tree adds up to. Only the listed processes are read.
        for pid in descendants(&table, self.root.as_u32())
            .into_iter()
            .take(MAX_PROCESSES)
        {
            if let Some(process) = table.get_mut(&pid)
                && let Some(memory) = proportional_memory(pid)
            {
                process.memory = memory;
            }
        }
        let sample = sample_from(&table, self.root.as_u32(), self.cores)?;
        if rescan {
            self.known = descendants(&table, self.root.as_u32())
                .into_iter()
                .map(Pid::from_u32)
                .collect();
        }
        Some(sample)
    }
}

/// The samples, kept up to date in the background.
pub struct PerfMonitor {
    latest: Option<Sample>,
    /// Windows showing the details: they follow every sample.
    watchers: usize,
    /// `(cpu_percent, memory_bytes)`, oldest first.
    history: VecDeque<(f32, u64)>,
    _task: Task<()>,
}

struct GlobalPerfMonitor(Entity<PerfMonitor>);

impl Global for GlobalPerfMonitor {}

impl PerfMonitor {
    /// The monitor of this application, started on first use.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalPerfMonitor>() {
            return global.0.clone();
        }
        let monitor = cx.new(Self::start);
        cx.set_global(GlobalPerfMonitor(monitor.clone()));
        monitor
    }

    fn start(cx: &mut Context<Self>) -> Self {
        let task = cx.spawn(async move |this, cx| {
            let Some(mut reader) = Reader::new() else {
                log::warn!("the performance monitor cannot tell which process it is");
                return;
            };
            loop {
                // Reading /proc is quick but is no work for the UI thread.
                let (sample, back) = cx
                    .background_spawn(async move {
                        let sample = reader.sample();
                        (sample, reader)
                    })
                    .await;
                reader = back;
                if let Some(sample) = sample
                    && this.update(cx, |this, cx| this.record(sample, cx)).is_err()
                {
                    return;
                }
                cx.background_executor().timer(SAMPLE_INTERVAL).await;
            }
        });
        Self {
            latest: None,
            watchers: 0,
            history: VecDeque::new(),
            _task: task,
        }
    }

    /// A window showing the details opens or closes.
    pub fn watch(&mut self, watching: bool) {
        self.watchers = if watching {
            self.watchers + 1
        } else {
            self.watchers.saturating_sub(1)
        };
    }

    fn record(&mut self, sample: Sample, cx: &mut Context<Self>) {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history
            .push_back((sample.cpu_percent, sample.memory_bytes));
        // The status bar shows two rounded numbers: nothing is repainted while
        // they stay the same (a repaint every sample would keep an idle
        // editor awake), unless a details window is open.
        let shown = |sample: &Sample| {
            (
                format_cpu(sample.cpu_percent),
                format_memory(sample.memory_bytes),
            )
        };
        let changed = self
            .latest
            .as_ref()
            .is_none_or(|before| shown(before) != shown(&sample));
        self.latest = Some(sample);
        if changed || self.watchers > 0 {
            cx.notify();
        }
    }

    pub fn latest(&self) -> Option<&Sample> {
        self.latest.as_ref()
    }

    pub fn history(&self) -> impl Iterator<Item = &(f32, u64)> {
        self.history.iter()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_proportional_size_is_read_from_a_rollup() {
        let rollup = "55d0-7ffd [rollup]\nRss:   631652 kB\nPss:   617898 kB\nPss_Anon: 5 kB\n";
        assert_eq!(super::parse_pss(rollup), Some(617_898 * 1024));
        assert_eq!(super::parse_pss("Rss: 1 kB\n"), None);
        assert_eq!(super::parse_pss("Pss: lots kB\n"), None);
    }

    use super::*;

    fn process(
        pid: u32,
        parent: Option<u32>,
        name: &str,
        cmd: &[&str],
        cpu: f32,
        memory: u64,
    ) -> RawProcess {
        RawProcess {
            pid,
            parent,
            name: name.into(),
            cmd: cmd.iter().map(|argument| argument.to_string()).collect(),
            cpu,
            memory,
            is_thread: false,
        }
    }

    fn table(processes: Vec<RawProcess>) -> HashMap<u32, RawProcess> {
        processes
            .into_iter()
            .map(|process| (process.pid, process))
            .collect()
    }

    #[test]
    fn the_tree_below_the_editor_is_what_is_counted() {
        let processes = table(vec![
            process(1, None, "init", &[], 90.0, 1_000_000_000),
            process(10, Some(1), "codoxa", &[], 40.0, 600_000_000),
            process(
                11,
                Some(10),
                "node",
                &[
                    "node",
                    "/opt/runtimes/node/host.js",
                    "/home/a/ext/esbenp.prettier-vscode-12.4.0",
                ],
                20.0,
                80_000_000,
            ),
            process(
                12,
                Some(11),
                "node",
                &["node", "/x/vtsls.js", "--stdio"],
                40.0,
                120_000_000,
            ),
            process(20, Some(1), "firefox", &[], 50.0, 900_000_000),
        ]);
        let sample = sample_from(&processes, 10, 4).expect("the editor is in the table");
        let pids: Vec<u32> = sample.processes.iter().map(|process| process.pid).collect();
        assert_eq!(pids, [10, 12, 11], "the editor first, then by memory");
        assert_eq!(
            sample.memory_bytes, 800_000_000,
            "firefox and init are not ours"
        );
        // 100% of one core is 25% of a four-core machine.
        assert!(
            (sample.cpu_percent - 25.0).abs() < 0.01,
            "{}",
            sample.cpu_percent
        );
        let labels: Vec<&str> = sample
            .processes
            .iter()
            .map(|process| process.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "Codoxa",
                "node vtsls.js",
                "VS Code extension esbenp.prettier-vscode-12.4.0"
            ]
        );
    }

    #[test]
    fn threads_are_not_processes_and_their_memory_is_not_added_up() {
        let mut processes = table(vec![
            process(10, Some(1), "codoxa", &[], 40.0, 600_000_000),
            process(11, Some(10), "node", &["node", "a.js"], 10.0, 80_000_000),
        ]);
        // Threads of the editor, each reported with the memory of the editor.
        for pid in 100..110 {
            let mut thread = process(pid, Some(10), "Worker", &[], 1.0, 600_000_000);
            thread.is_thread = true;
            processes.insert(pid, thread);
        }
        let sample = sample_from(&processes, 10, 1).unwrap();
        assert_eq!(sample.processes.len(), 2, "{:?}", sample.processes);
        assert_eq!(sample.memory_bytes, 680_000_000);
    }

    #[test]
    fn a_recycled_pid_cannot_make_the_walk_loop() {
        let processes = table(vec![
            process(1, Some(2), "a", &[], 0.0, 0),
            process(2, Some(1), "b", &[], 0.0, 0),
        ]);
        let mut found = descendants(&processes, 1);
        found.sort();
        assert_eq!(found, [1, 2]);
    }

    #[test]
    fn the_relay_and_plain_programs_are_named() {
        assert_eq!(
            describe(
                &process(
                    5,
                    None,
                    "native-osscode-lsp",
                    &["native-osscode-lsp", "--connect", "/run/hub.sock"],
                    0.0,
                    0
                ),
                false
            ),
            "VS Code language server relay"
        );
        assert_eq!(
            describe(&process(6, None, "bash", &["bash"], 0.0, 0), false),
            "bash"
        );
        assert_eq!(
            describe(
                &process(7, None, "node", &["node", "host.js"], 0.0, 0),
                false
            ),
            "node host.js",
            "no `runtimes` in the path: not ours"
        );
    }

    #[test]
    fn labels_never_show_the_arguments_of_a_program() {
        let named =
            |name: &str, cmd: &[&str]| describe(&process(5, None, name, cmd, 0.0, 0), false);
        // A token in a header, a URL with a query, a user and a host, a
        // command string, a file the person opened.
        assert_eq!(
            named(
                "curl",
                &[
                    "curl",
                    "-H",
                    "Authorization: Bearer a.b.c",
                    "https://x.test/?token=a.b"
                ]
            ),
            "curl"
        );
        assert_eq!(
            named("curl", &["curl", "https://x.test/?token=a.b"]),
            "curl"
        );
        assert_eq!(named("ssh", &["ssh", "user@host.example.com"]), "ssh");
        assert_eq!(named("sh", &["sh", "-c", "echo foo.bar"]), "sh");
        assert_eq!(named("vim", &["vim", "notes.txt"]), "vim");
        assert_eq!(
            named("node", &["node", "/home/me/.cache/vtsls.js", "--stdio"]),
            "node vtsls.js"
        );
        assert_eq!(
            named("node", &["node", "my script.js"]),
            "node",
            "a name with a space is not a script name"
        );
        assert_eq!(named("node", &["node", "a@b.js"]), "node");
        assert_eq!(
            named("bash\u{1b}[31m", &["bash"]),
            "bash[31m",
            "control characters are dropped"
        );
        assert_eq!(named(&"x".repeat(200), &[]).chars().count(), MAX_LABEL + 1);
        assert_eq!(
            describe(
                &process(
                    6,
                    None,
                    "node",
                    &["node", "C:\\x\\runtimes\\node\\host.js"],
                    0.0,
                    0
                ),
                false
            ),
            "node host.js",
            "a Windows path is not the layout of the runtimes this editor ships: named as any script"
        );
    }

    #[test]
    fn without_the_editor_in_the_table_there_is_no_sample() {
        let processes = table(vec![process(1, None, "init", &[], 1.0, 1)]);
        assert!(sample_from(&processes, 10, 4).is_none());
    }

    #[test]
    fn numbers_are_shown_the_way_people_read_them() {
        assert_eq!(format_memory(812 * 1024 * 1024), "812 MB");
        assert_eq!(format_memory(1536 * 1024 * 1024), "1.5 GB");
        assert_eq!(format_cpu(3.456), "3.5%");
        assert_eq!(format_cpu(42.0), "42%");
    }

    #[test]
    fn the_real_system_reports_the_test_process_itself() {
        // Threads, which Linux lists as processes of their own.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads: Vec<_> = (0..24)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                })
            })
            .collect();
        let mut reader = Reader::new().expect("the current pid is known");
        let first = reader.sample().expect("this process is listed");
        assert_eq!(first.processes[0].label, "Codoxa");
        assert!(first.memory_bytes > 1_000_000, "{}", first.memory_bytes);
        // A second reading refreshes only the known processes.
        // Work for a moment, so that there is processor time to see.
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            std::hint::black_box((0..10_000u64).sum::<u64>());
        }
        let second = reader.sample().expect("this process is listed");
        assert_eq!(second.processes[0].pid, first.processes[0].pid);
        assert!(
            second.processes[0].cpu_percent > 0.0,
            "{:?}",
            second.processes[0]
        );
        // 24 threads are running: they are not listed as processes, and the
        // memory is about the process's own, not 25 times it.
        assert!(
            second.processes.len() < 24,
            "{} entries",
            second.processes.len()
        );
        let resident = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    line.strip_prefix("VmRSS:")?
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()
                })
            })
            .unwrap_or(0)
            * 1024;
        assert!(
            second.memory_bytes < resident * 3 / 2 + 200 * 1024 * 1024,
            "{} against {resident}",
            second.memory_bytes
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for thread in threads {
            thread.join().ok();
        }
    }

    #[gpui::test]
    async fn the_monitor_keeps_sampling_in_the_background(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let monitor = cx.update(PerfMonitor::global);
        cx.run_until_parked();
        let first = monitor.read_with(cx, |monitor, _| monitor.latest().cloned());
        assert!(
            first.is_some_and(|sample| sample.memory_bytes > 0),
            "a first sample is taken at once"
        );
        cx.executor()
            .advance_clock(SAMPLE_INTERVAL + Duration::from_millis(1));
        cx.run_until_parked();
        let samples = monitor.read_with(cx, |monitor, _| monitor.history().count());
        assert_eq!(samples, 2, "and one more each interval");
        // The same monitor serves every window.
        let again = cx.update(PerfMonitor::global);
        assert_eq!(again.entity_id(), monitor.entity_id());
    }
}
