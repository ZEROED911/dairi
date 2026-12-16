//! "Maximum performance" (off by default): for the time the game runs,
//! Windows' power plan is the fastest one the PC has (Ultimate, else High
//! performance), the processor's minimum state is 100% and no core is
//! parked; the game process runs above normal priority; and on an NVIDIA
//! card the game's own driver profile prefers maximum performance.
//!
//! Every change is said in the launcher's log and undone when the game
//! closes. What is to be put back is written to [`UNDO_FILE`] before the
//! first change, so a launcher or PC that stops before the game closes puts
//! it back at its next start ([`undo_left_over`]).
//!
//! The NVIDIA setting is the one exception to "undone at close": it lives
//! in the game's own driver profile (`larp nvprofile --power`), which the
//! driver applies only while the game runs, so between sessions it changes
//! nothing on the PC; writing it needs an administrator prompt, and one at
//! every start and close would be too many. It is put back
//! ([`NVIDIA_FILE`]) at the first start after the switch is turned off.
//!
//! Hardware-accelerated GPU scheduling, Game Mode and Memory Integrity are
//! only reported, each with one line on how to change it, and programs
//! taking processor time in the background are named, never closed.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// The record of what to put back, beside the launcher's config.
pub const UNDO_FILE: &str = "maximum-performance-undo.json";
/// The NVIDIA power mode the game's profile had before the switch.
pub const NVIDIA_FILE: &str = "maximum-performance-nvidia.json";

/// Windows' "Ultimate Performance" and "High performance" plans.
pub const ULTIMATE: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";
pub const HIGH: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
/// The processor's settings group, and in it the minimum processor state
/// (percent) and the least share of cores kept unparked (percent).
const SUB_PROCESSOR: &str = "54533251-82be-4824-96c1-47b60b740d00";
const PROCESSOR_MIN: &str = "893dee8e-2bef-41e0-89c6-b55d0929964c";
const CORES_UNPARKED_MIN: &str = "0cc5b647-c1df-4637-891a-dec35c318583";

/// The settings set to 100 while the game runs, with the words the log says.
const SETTINGS: [(&str, &str); 2] =
    [(PROCESSOR_MIN, "minimum processor state"), (CORES_UNPARKED_MIN, "cores kept unparked (core parking)")];

/// `powercfg.exe`: its standard output, `None` where it failed.
pub trait Powercfg {
    fn run(&mut self, args: &[&str]) -> Option<String>;
}

/// The real `powercfg.exe`.
pub struct System;

impl Powercfg for System {
    fn run(&mut self, args: &[&str]) -> Option<String> {
        let out = crate::process::command("powercfg.exe").args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// A setting's value before: plugged in and on battery.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Before {
    pub setting: String,
    pub ac: u32,
    pub dc: u32,
}

/// What [`apply`] changed, as [`undo`] puts it back.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Undo {
    /// The plan that was active, and the one made active.
    pub plan_before: Option<String>,
    pub plan_used: Option<String>,
    /// The values the used plan had.
    pub values: Vec<Before>,
}

/// Every GUID in `text`, lower case, in order.
fn guids(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .filter(|word| {
            let dashes: Vec<usize> = word.char_indices().filter(|&(_, c)| c == '-').map(|(i, _)| i).collect();
            word.len() == 36 && dashes == [8, 13, 18, 23]
        })
        .map(str::to_ascii_lowercase)
        .collect()
}

/// The plugged-in and battery values in `powercfg /query`'s output: its
/// last two hexadecimal numbers (the lines' words are in the PC's language;
/// the current AC then DC index close the output).
fn query_values(text: &str) -> Option<(u32, u32)> {
    let numbers: Vec<u32> = text
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("0x").and_then(|hex| u32::from_str_radix(hex, 16).ok()))
        .collect();
    match numbers[..] {
        [.., ac, dc] => Some((ac, dc)),
        _ => None,
    }
}

/// The plan to use: Ultimate where the PC has it, else High performance,
/// else the active one (its processor settings are still raised).
fn fastest_plan(listed: &[String], active: Option<&str>) -> Option<String> {
    [ULTIMATE, HIGH]
        .into_iter()
        .find(|plan| listed.iter().any(|l| l == plan))
        .map(str::to_owned)
        .or_else(|| active.map(str::to_owned))
}

/// Puts back what a launcher that stopped before the game closed left
/// changed, and says so; nothing without [`UNDO_FILE`].
pub fn undo_left_over(base: &Path, powercfg: &mut impl Powercfg, note: &mut impl FnMut(String)) {
    if base.join(UNDO_FILE).is_file() {
        note("Maximum performance: putting back the power settings of a session that did not close normally.".into());
        undo(base, powercfg, note);
    }
}

/// Sets the fastest plan and its processor settings, having written first
/// what to put back. Each change is said.
pub fn apply(base: &Path, powercfg: &mut impl Powercfg, note: &mut impl FnMut(String)) -> Undo {
    undo_left_over(base, powercfg, note);
    let active = powercfg.run(&["/getactivescheme"]).and_then(|t| guids(&t).into_iter().next());
    let listed = powercfg.run(&["/list"]).map(|t| guids(&t)).unwrap_or_default();
    let Some(plan) = fastest_plan(&listed, active.as_deref()) else {
        note("Maximum performance: Windows' power plan could not be read; nothing changed.".into());
        return Undo::default();
    };
    let values: Vec<Before> = SETTINGS
        .iter()
        .filter_map(|&(setting, _)| {
            let (ac, dc) = query_values(&powercfg.run(&["/query", &plan, SUB_PROCESSOR, setting])?)?;
            Some(Before { setting: setting.to_owned(), ac, dc })
        })
        .collect();
    let undo = Undo { plan_before: active.clone(), plan_used: Some(plan.clone()), values };
    if let Err(error) = save(base, &undo) {
        note(format!("Maximum performance: could not write what to put back ({error}); nothing changed."));
        return Undo::default();
    }
    if active.as_deref() != Some(&plan) {
        let done = powercfg.run(&["/setactive", &plan]).is_some();
        note(format!(
            "Maximum performance: power plan {} -> {}{}",
            plan_name(active.as_deref()),
            plan_name(Some(&plan)),
            if done { "" } else { " (refused)" }
        ));
    }
    for before in &undo.values {
        if before.ac == 100 && before.dc == 100 {
            continue;
        }
        let words = SETTINGS.iter().find(|(s, _)| *s == before.setting).map_or("", |(_, w)| w);
        let ac = powercfg.run(&["/setacvalueindex", &plan, SUB_PROCESSOR, &before.setting, "100"]).is_some();
        let dc = powercfg.run(&["/setdcvalueindex", &plan, SUB_PROCESSOR, &before.setting, "100"]).is_some();
        note(format!(
            "Maximum performance: {words} {}% -> 100% plugged in, {}% -> 100% on battery{}",
            before.ac,
            before.dc,
            if ac && dc { "" } else { " (refused)" }
        ));
    }
    // A plan's values take effect when it is made active.
    powercfg.run(&["/setactive", &plan]);
    undo
}

/// Puts back what [`UNDO_FILE`] says, says each step, and removes the file.
pub fn undo(base: &Path, powercfg: &mut impl Powercfg, note: &mut impl FnMut(String)) {
    let path = base.join(UNDO_FILE);
    let Some(undo) = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Undo>(&bytes).ok()) else {
        let _ = fs::remove_file(&path);
        return;
    };
    if let Some(plan) = &undo.plan_used {
        for before in &undo.values {
            let words = SETTINGS.iter().find(|(s, _)| *s == before.setting).map_or("", |(_, w)| w);
            let ac = before.ac.to_string();
            let dc = before.dc.to_string();
            let done = powercfg.run(&["/setacvalueindex", plan, SUB_PROCESSOR, &before.setting, &ac]).is_some()
                & powercfg.run(&["/setdcvalueindex", plan, SUB_PROCESSOR, &before.setting, &dc]).is_some();
            if before.ac != 100 || before.dc != 100 {
                note(format!(
                    "Maximum performance undone: {words} back to {ac}% plugged in, {dc}% on battery{}",
                    if done { "" } else { " (refused)" }
                ));
            }
        }
    }
    let back = undo.plan_before.as_ref().or(undo.plan_used.as_ref());
    if let Some(plan) = back {
        let done = powercfg.run(&["/setactive", plan]).is_some();
        if undo.plan_before != undo.plan_used {
            note(format!(
                "Maximum performance undone: power plan back to {}{}",
                plan_name(Some(plan)),
                if done { "" } else { " (refused)" }
            ));
        }
    }
    let _ = fs::remove_file(&path);
}

fn save(base: &Path, undo: &Undo) -> std::io::Result<()> {
    fs::create_dir_all(base)?;
    let path = base.join(UNDO_FILE);
    let temp: PathBuf = base.join(format!("{UNDO_FILE}.tmp"));
    fs::write(&temp, serde_json::to_vec_pretty(undo).map_err(std::io::Error::other)?)?;
    fs::rename(temp, path)
}

/// A plan's name for the log.
fn plan_name(plan: Option<&str>) -> String {
    match plan {
        Some(ULTIMATE) => "Ultimate Performance".into(),
        Some(HIGH) => "High performance".into(),
        Some("381b4222-f694-41f0-9685-ff5bb260df2e") => "Balanced".into(),
        Some("a1841308-3542-4fab-9cfa-f35f4b2e6b3f") => "Power saver".into(),
        Some(other) => format!("plan {other}"),
        None => "(unknown)".into(),
    }
}

/// `power_before=0x5` in `larp nvprofile --power`'s output.
pub fn nvidia_before(output: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        let hex = line.trim().strip_prefix("power_before=0x")?;
        u32::from_str_radix(hex, 16).ok()
    })
}

#[derive(Deserialize, Serialize)]
struct NvidiaBefore {
    before: u32,
}

/// The NVIDIA power mode the game's profile had before the switch, where
/// the switch set it and has not put it back.
pub fn nvidia_saved(base: &Path) -> Option<u32> {
    let bytes = fs::read(base.join(NVIDIA_FILE)).ok()?;
    serde_json::from_slice::<NvidiaBefore>(&bytes).ok().map(|n| n.before)
}

pub fn nvidia_save(base: &Path, before: u32) -> std::io::Result<()> {
    fs::create_dir_all(base)?;
    fs::write(base.join(NVIDIA_FILE), serde_json::to_vec(&NvidiaBefore { before }).map_err(std::io::Error::other)?)
}

pub fn nvidia_forget(base: &Path) {
    let _ = fs::remove_file(base.join(NVIDIA_FILE));
}

/// One line each on settings the switch does not change, with how to
/// change them: hardware-accelerated GPU scheduling (`hags`: 2 on, 1 off),
/// Game Mode (`game_mode_off`) and Memory Integrity (`memory_integrity`).
pub fn report_lines(hags: Option<u32>, game_mode_off: bool, memory_integrity: Option<bool>) -> Vec<String> {
    let mut lines = Vec::new();
    match hags {
        Some(2) => lines.push("Report: hardware-accelerated GPU scheduling is on.".to_owned()),
        Some(_) => lines.push(
            "Report: hardware-accelerated GPU scheduling is off. To change: Settings > System > Display > Graphics > \
             Change default graphics settings (needs a restart)."
                .to_owned(),
        ),
        None => {}
    }
    lines.push(if game_mode_off {
        "Report: Game Mode is off. To change: Settings > Gaming > Game Mode.".to_owned()
    } else {
        "Report: Game Mode is on.".to_owned()
    });
    match memory_integrity {
        Some(true) => lines.push(
            "Report: Memory Integrity (core isolation) is on; it can cost frames in games. To change: Windows \
             Security > Device security > Core isolation details > Memory integrity (needs a restart; it is a \
             security protection, so it stays your choice)."
                .to_owned(),
        ),
        Some(false) => lines.push("Report: Memory Integrity (core isolation) is off.".to_owned()),
        None => {}
    }
    lines
}

/// A program's processor use over the sample.
#[derive(Clone, Debug, PartialEq)]
pub struct Busy {
    pub name: String,
    /// Percent of the whole processor (all its threads).
    pub percent: f64,
}

/// The programs over `least` percent of the whole processor, busiest first,
/// at most `most`; `samples` holds (process id, name, processor time
/// before, after) in 100 ns units over `wall_100ns` on `threads` threads.
pub fn busiest(samples: &[(u32, String, u64, u64)], wall_100ns: u64, threads: u32, least: f64, most: usize) -> Vec<Busy> {
    let whole = wall_100ns as f64 * f64::from(threads.max(1));
    if whole <= 0.0 {
        return Vec::new();
    }
    let mut busy: Vec<Busy> = samples
        .iter()
        .map(|(_, name, before, after)| Busy { name: name.clone(), percent: after.saturating_sub(*before) as f64 * 100.0 / whole })
        .filter(|b| b.percent >= least)
        .collect();
    busy.sort_by(|a, b| b.percent.total_cmp(&a.percent));
    busy.truncate(most);
    busy
}

/// The processor time of every process the launcher may read, by id and
/// name, in 100 ns units. One snapshot of the process list, from the
/// launcher (never inside the game).
#[cfg(windows)]
pub fn processor_times() -> Vec<(u32, String, u64)> {
    use windows::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::{
            Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    let mut out = Vec::new();
    // SAFETY: plain Win32 calls with structures sized as they ask; every
    // handle opened is closed.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let pid = entry.th32ProcessID;
            if pid != 0 {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    let (mut a, mut b, mut kernel, mut user) =
                        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
                    if GetProcessTimes(process, &mut a, &mut b, &mut kernel, &mut user).is_ok() {
                        let time = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
                        out.push((pid, name, time(kernel) + time(user)));
                    }
                    let _ = CloseHandle(process);
                }
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

#[cfg(not(windows))]
pub fn processor_times() -> Vec<(u32, String, u64)> {
    Vec::new()
}

/// Programs taking processor time now: two looks `wait` apart. Leaves out
/// the system's idle time and this launcher.
pub fn background_programs(wait: std::time::Duration) -> Vec<Busy> {
    let first = processor_times();
    let started = std::time::Instant::now();
    std::thread::sleep(wait);
    let second = processor_times();
    let wall = u64::try_from(started.elapsed().as_nanos() / 100).unwrap_or(u64::MAX);
    let me = std::process::id();
    let samples: Vec<(u32, String, u64, u64)> = second
        .into_iter()
        .filter(|(pid, name, _)| *pid != me && !name.eq_ignore_ascii_case("System Idle Process"))
        .filter_map(|(pid, name, after)| {
            let before = first.iter().find(|(p, n, _)| *p == pid && *n == name)?.2;
            Some((pid, name, before, after))
        })
        .collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1));
    busiest(&samples, wall, threads, 2.0, 6)
}

/// Raises the game's process to above-normal priority (it ends with the
/// process; nothing to put back).
#[cfg(windows)]
pub fn raise_priority(child: &std::process::Child) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, SetPriorityClass},
    };
    // SAFETY: the child's own process handle, alive while `child` is.
    unsafe { SetPriorityClass(HANDLE(child.as_raw_handle()), ABOVE_NORMAL_PRIORITY_CLASS).is_ok() }
}

#[cfg(not(windows))]
pub fn raise_priority(_child: &std::process::Child) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";

    /// A `powercfg` with a PC's state: plans, the active one, the values.
    #[derive(Clone, PartialEq, Debug)]
    struct Fake {
        plans: Vec<String>,
        active: String,
        values: HashMap<(String, String), (u32, u32)>,
        refuse_setactive: bool,
    }

    impl Fake {
        fn new(plans: &[&str]) -> Fake {
            let mut values = HashMap::new();
            for plan in plans {
                values.insert((plan.to_string(), PROCESSOR_MIN.to_owned()), (5, 5));
                values.insert((plan.to_string(), CORES_UNPARKED_MIN.to_owned()), (10, 10));
            }
            Fake { plans: plans.iter().map(|p| p.to_string()).collect(), active: BALANCED.into(), values, refuse_setactive: false }
        }
    }

    impl Powercfg for Fake {
        fn run(&mut self, args: &[&str]) -> Option<String> {
            match args {
                ["/getactivescheme"] => Some(format!("Power Scheme GUID: {}  (Balanced)", self.active)),
                ["/list"] => Some(self.plans.iter().map(|p| format!("Power Scheme GUID: {p}  (x)\n")).collect()),
                ["/query", plan, _, setting] => {
                    let (ac, dc) = self.values.get(&(plan.to_string(), setting.to_string()))?;
                    Some(format!(
                        "  Minimum Possible Setting: 0x00000000\n  Maximum Possible Setting: 0x00000064\n  \
                         Possible Settings increment: 0x00000001\n  Possible Settings units: %\n\
                         Current AC Power Setting Index: {ac:#010x}\nCurrent DC Power Setting Index: {dc:#010x}\n"
                    ))
                }
                ["/setactive", plan] => {
                    if self.refuse_setactive {
                        return None;
                    }
                    self.plans.iter().any(|p| p == plan).then(|| self.active = plan.to_string()).map(|()| String::new())
                }
                [set @ ("/setacvalueindex" | "/setdcvalueindex"), plan, _, setting, value] => {
                    let entry = self.values.get_mut(&(plan.to_string(), setting.to_string()))?;
                    let value = value.parse().ok()?;
                    if *set == "/setacvalueindex" { entry.0 = value } else { entry.1 = value }
                    Some(String::new())
                }
                _ => None,
            }
        }
    }

    fn base(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("maxperf-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_fastest_plan_is_used_and_everything_is_put_back_at_close() {
        let dir = base("close");
        let mut pc = Fake::new(&[BALANCED, HIGH, ULTIMATE]);
        let start = pc.clone();
        let mut lines = Vec::new();
        apply(&dir, &mut pc, &mut |l| lines.push(l));
        assert_eq!(pc.active, ULTIMATE);
        assert_eq!(pc.values[&(ULTIMATE.to_owned(), PROCESSOR_MIN.to_owned())], (100, 100));
        assert_eq!(pc.values[&(ULTIMATE.to_owned(), CORES_UNPARKED_MIN.to_owned())], (100, 100));
        assert!(dir.join(UNDO_FILE).is_file());
        assert_eq!(lines.len(), 3, "{lines:?}");
        undo(&dir, &mut pc, &mut |l| lines.push(l));
        assert_eq!(pc, start);
        assert!(!dir.join(UNDO_FILE).exists());
        assert_eq!(lines.len(), 6, "every change and its undo said: {lines:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_session_that_did_not_close_is_put_back_at_the_next_start() {
        let dir = base("crash");
        let mut pc = Fake::new(&[BALANCED, HIGH]);
        let start = pc.clone();
        apply(&dir, &mut pc, &mut |_| {});
        assert_eq!(pc.active, HIGH);
        // The launcher stopped: no undo. Its next start:
        let mut lines = Vec::new();
        undo_left_over(&dir, &mut pc, &mut |l| lines.push(l));
        assert_eq!(pc, start);
        assert!(lines[0].contains("did not close normally"));
        // And a new session over a left-over record still ends where it began.
        apply(&dir, &mut pc, &mut |_| {});
        apply(&dir, &mut pc, &mut |_| {});
        undo(&dir, &mut pc, &mut |_| {});
        assert_eq!(pc, start);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn what_to_put_back_is_written_before_the_first_change() {
        let dir = base("first");
        let mut pc = Fake::new(&[BALANCED, HIGH]);
        pc.refuse_setactive = true;
        apply(&dir, &mut pc, &mut |_| {});
        let saved: Undo = serde_json::from_slice(&fs::read(dir.join(UNDO_FILE)).unwrap()).unwrap();
        assert_eq!(saved.plan_before.as_deref(), Some(BALANCED));
        assert_eq!(saved.plan_used.as_deref(), Some(HIGH));
        assert_eq!(saved.values[0], Before { setting: PROCESSOR_MIN.into(), ac: 5, dc: 5 });
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn without_a_faster_plan_the_active_one_is_raised_and_put_back() {
        let dir = base("balanced");
        let mut pc = Fake::new(&[BALANCED]);
        let start = pc.clone();
        apply(&dir, &mut pc, &mut |_| {});
        assert_eq!(pc.active, BALANCED);
        assert_eq!(pc.values[&(BALANCED.to_owned(), PROCESSOR_MIN.to_owned())], (100, 100));
        undo(&dir, &mut pc, &mut |_| {});
        assert_eq!(pc, start);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_outputs_are_read_in_any_language() {
        assert_eq!(query_values("Aktueller Wechselstromindex: 0x00000005\nAktueller Gleichstromindex: 0x00000064"), Some((5, 100)));
        assert_eq!(query_values("nothing"), None);
        assert_eq!(nvidia_before("power_before=0x5\nNVIDIA driver profile: ..."), Some(5));
        assert_eq!(nvidia_before("NVIDIA driver profile: nothing to set here"), None);
    }

    #[test]
    fn background_programs_are_the_busiest_over_the_floor() {
        let samples = vec![
            (1, "a.exe".to_owned(), 0, 10_000_000),
            (2, "b.exe".to_owned(), 0, 100_000),
            (3, "c.exe".to_owned(), 5, 40_000_000),
        ];
        // One second on 10 threads: 100,000,000 units of 100 ns.
        let busy = busiest(&samples, 10_000_000, 10, 2.0, 6);
        assert_eq!(busy.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["c.exe", "a.exe"]);
        assert!((busy[0].percent - 40.0).abs() < 0.01);
    }

    #[test]
    fn the_report_says_how_to_change_what_it_does_not() {
        let lines = report_lines(Some(1), true, Some(true));
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.contains("To change")));
        let lines = report_lines(Some(2), false, Some(false));
        assert!(lines.iter().all(|l| !l.contains("To change")));
    }
}
