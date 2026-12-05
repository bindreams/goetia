//! TEMPORARY measurement for fix/launchd-calendar-hang, removed before the final push: the `Registered` lines a
//! live `log stream` delivers against those `log show` reads from the store, with an optional flood of matching
//! lines (`PROBE_FLOOD`, a count) logged while the timer registers.

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use goetia::backend::launchd::manager::Launchd;
use goetia::manager::ServiceManager as _;
use goetia::testing::{system_zone, task};

use crate::calendar::registered_fires;
use crate::launchd::{Guard, print_job};
use crate::support::tasks::id_of;
use crate::support::{self, Group, cmd, launchd_group};
use crate::tasks::ChildGuard;

const RELOG: Duration = Duration::from_millis(100);

const FLOOD: &str = "import sys, syslog\nfor i in range(int(sys.argv[1])):\n    syslog.syslog(syslog.LOG_NOTICE, 'StartCalendarInterval flood %d' % i)\n";

struct Stream {
    lines: mpsc::Receiver<String>,
    _child: ChildGuard,
}

impl Stream {
    fn start() -> Self {
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "exec log stream --level debug --style compact --predicate 'eventMessage CONTAINS \"StartCalendarInterval\"' 2>&1",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn `log stream`");
        let stdout = child.stdout.take().expect("a piped stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stream = Self {
            lines,
            _child: ChildGuard(child),
        };
        stream.lines.recv().expect("`log stream` ended");
        stream.until_canary("open", |_| {});
        stream
    }

    /// Logs a canary again every `RELOG` until the stream returns it; every other line goes to `each`.
    fn until_canary(&self, tag: &str, mut each: impl FnMut(&str)) {
        let canary = format!("StartCalendarInterval canary {tag} {}", std::process::id());
        let log_canary = || {
            cmd::run("logger", &[canary.as_str()]).expect_ok();
            Instant::now()
        };
        let mut logged = log_canary();
        loop {
            match self.lines.recv_timeout(RELOG.saturating_sub(logged.elapsed())) {
                Ok(line) if line.contains(&canary) => return,
                Ok(line) => {
                    each(&line);
                    if logged.elapsed() >= RELOG {
                        logged = log_canary();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => logged = log_canary(),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("`log stream` ended"),
            }
        }
    }
}

#[skuld::test]
fn probe_stream_against_log_show(#[fixture(launchd_group)] _group: &Group) {
    const SCHEDULE: &str = "*/15 9-17 * * 1-5";
    let flood: usize = std::env::var("PROBE_FLOOD").map_or(0, |v| v.parse().expect("PROBE_FLOOD is a count"));
    let id = support::random_test_id();
    let task_id = id_of(&id);
    let timer = format!("{id}@timer");
    let mgr = Launchd::new();
    let _guard = Guard::install(
        &mgr,
        &task(&id, ["/bin/sleep", "300"].map(String::from).to_vec(), Some(SCHEDULE)),
    );
    let stream = Stream::start();
    eprintln!("PROBE attached");

    let mut flooder = (flood > 0).then(|| {
        let child = Command::new("/usr/bin/python3")
            .args(["-I", "-c", FLOOD, &flood.to_string()])
            .spawn()
            .expect("spawn the flood");
        loop {
            if stream
                .lines
                .recv()
                .expect("`log stream` ended")
                .contains("StartCalendarInterval flood")
            {
                break;
            }
        }
        ChildGuard(child)
    });
    eprintln!("PROBE flooding={}", flooder.is_some());

    let zone = system_zone().expect("the system time zone");
    let before = SystemTime::now();
    mgr.enable(&task_id).expect("enable");
    let listed = print_job(&timer).stdout.matches("descriptor = ").count();
    eprintln!("PROBE enabled listed={listed}");
    let shown_at = Instant::now();
    let shown = registered_fires(&timer, listed, &zone, before);
    eprintln!(
        "PROBE log_show entries={} secs={:.2}",
        shown.len(),
        shown_at.elapsed().as_secs_f64()
    );

    if let Some(flooder) = flooder.as_mut() {
        let status = flooder.0.wait().expect("wait for the flood");
        eprintln!("PROBE flood exited {status}");
    }
    let prefix = format!("Registered StartCalendarInterval: {timer}.");
    let mut entries = BTreeSet::new();
    let mut floods = 0usize;
    let mut markers = Vec::new();
    stream.until_canary("close", |line| {
        if let Some((_, rest)) = line.split_once(prefix.as_str()) {
            entries.insert(rest.split_once(": ").map_or(rest, |(entry, _)| entry).to_string());
        } else if line.contains("StartCalendarInterval flood") {
            floods += 1;
        } else if !line.contains("StartCalendarInterval") || line.to_lowercase().contains("drop") {
            markers.push(line.to_string());
        }
    });
    for marker in &markers {
        eprintln!("PROBE marker {marker}");
    }
    eprintln!(
        "PROBE RESULT flood={flood} listed={listed} log_show_entries={} stream_entries={} stream_floods={floods} markers={}",
        shown.len(),
        entries.len(),
        markers.len()
    );
}

/// What the store and launchd hold when the `Registered` lines of `label` stall.
pub(crate) fn diag_dump(label: &str, start: &str, seen: &BTreeSet<String>) {
    eprintln!("DIAG DUMP {label} since {start}: {} entries seen", seen.len());
    let printed = print_job(label).stdout;
    let marker = format!("{label}.");
    let listed: BTreeSet<String> = printed
        .lines()
        .filter_map(|line| line.trim().strip_prefix(marker.as_str()))
        .filter_map(|rest| rest.split_once(" => ").map(|(id, _)| id.to_string()))
        .collect();
    let missing: Vec<&String> = listed.difference(seen).collect();
    eprintln!(
        "DIAG listed ids {}, missing {}: {missing:?}",
        listed.len(),
        missing.len()
    );
    let uea = cmd::run("launchctl", &["print", "system/com.apple.UserEventAgent-System"]).stdout;
    for line in uea
        .lines()
        .filter(|l| l.contains("pid =") || l.contains("state =") || l.contains("runs ="))
    {
        eprintln!("DIAG uea {}", line.trim());
    }
    let queries = [
        ("uea", "process == \"UserEventAgent\"".to_string()),
        ("label", format!("eventMessage CONTAINS \"{label}\"")),
        (
            "loss",
            "process == \"logd\" OR eventMessage CONTAINS[c] \"quarantin\" OR eventMessage CONTAINS[c] \"dropped\""
                .to_string(),
        ),
    ];
    for (name, predicate) in queries {
        let shown = cmd::run(
            "log",
            &[
                "show",
                "--info",
                "--debug",
                "--style",
                "compact",
                "--start",
                start,
                "--predicate",
                &predicate,
            ],
        );
        let lines: Vec<&str> = shown.stdout.lines().collect();
        let registered = lines
            .iter()
            .filter(|l| l.contains(&format!("Registered StartCalendarInterval: {label}.")))
            .count();
        eprintln!(
            "DIAG query {name}: exit {:?}, {} lines, {registered} Registered lines of the label",
            shown.code,
            lines.len()
        );
        for line in lines
            .iter()
            .filter(|l| !l.contains(&format!("Registered StartCalendarInterval: {label}.")))
            .take(150)
        {
            eprintln!("DIAG {name} | {}", line.chars().take(300).collect::<String>());
        }
        for line in shown.stderr.lines().take(20) {
            eprintln!("DIAG {name} stderr | {line}");
        }
    }
}
