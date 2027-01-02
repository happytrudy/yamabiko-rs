//! Linux-only sampling for -v. Missing procfs entries just omit that measurement.
use std::collections::HashMap;
use std::fmt::Write;
use std::fs;

fn thread_ticks(stat: &str) -> Option<u64> {
    // comm (field 2) can contain spaces and parentheses. utime and stime are 14 and 15.
    let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace();
    let user: u64 = fields.nth(11)?.parse().ok()?;
    user.checked_add(fields.next()?.parse().ok()?)
}

fn udp_errors(snmp: &str) -> Option<u64> {
    let mut lines = snmp.lines().filter_map(|line| line.strip_prefix("Udp:"));
    let index = lines
        .next()?
        .split_ascii_whitespace()
        .position(|field| field == "RcvbufErrors")?;
    lines
        .next()?
        .split_ascii_whitespace()
        .nth(index)?
        .parse()
        .ok()
}

#[derive(Default)]
pub struct Sample {
    threads: HashMap<u32, u64>,
    errors: Option<u64>,
}

impl Sample {
    pub fn read() -> Self {
        let mut threads = HashMap::new();
        if let Ok(tasks) = fs::read_dir("/proc/self/task") {
            for task in tasks.flatten() {
                let Ok(id) = task.file_name().to_string_lossy().parse() else {
                    continue;
                };
                let Ok(stat) = fs::read_to_string(task.path().join("stat")) else {
                    continue;
                };
                if let Some(ticks) = thread_ticks(&stat) {
                    threads.insert(id, ticks);
                }
            }
        }
        let errors = fs::read_to_string("/proc/net/snmp")
            .ok()
            .and_then(|s| udp_errors(&s));
        Self { threads, errors }
    }

    pub fn delta(&self, previous: &Self, seconds: f64) -> String {
        let mut out = String::new();
        let busy = self
            .threads
            .iter()
            .filter_map(|(id, ticks)| ticks.checked_sub(*previous.threads.get(id)?))
            .max();
        // SAFETY: _SC_CLK_TCK is a valid sysconf selector and takes no pointer arguments.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if let Some(ticks) = busy.filter(|_| hz > 0 && seconds > 0.) {
            let pct = ticks as f64 * 100. / hz as f64 / seconds;
            let _ = write!(out, " busy_thread={:.0}%", pct.min(100.));
        }
        if let (Some(count), Some(prev)) = (self.errors, previous.errors) {
            let _ = write!(
                out,
                " system_udp_rcvbuf_errors=+{}",
                count.saturating_sub(prev)
            );
        }
        out
    }
}

#[test]
fn parse_proc_stats() {
    assert_eq!(
        thread_ticks("7 (thread) name) S 1 2 3 4 5 6 7 8 9 10 30 12 99"),
        Some(42)
    );
    assert_eq!(
        udp_errors("Ip: In\nUdp: InDatagrams RcvbufErrors IgnoredMulti\nUdp: 42 9 0\n"),
        Some(9)
    );
    assert_eq!(thread_ticks(""), None);
    assert_eq!(udp_errors("Udp: RcvbufErrors"), None);
}
