//! This PC: Claude Code agents at work, Claude Code processes, RAM.
//!
//! An agent counts as working while its transcript was written recently.
//! Claude Code appends every message and tool result to a `.jsonl` file:
//! `<config>/projects/<project>/<session>.jsonl` for a session and
//! `<config>/projects/<project>/<session>/subagents/agent-*.jsonl` for each
//! subagent it started.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// A transcript written within this many seconds counts as a working agent.
pub const ACTIVE_SECS: u64 = 120;

pub const GB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Stats {
    /// Sessions whose own transcript was written recently.
    pub sessions: u32,
    /// Subagents whose transcript was written recently.
    pub subagents: u32,
    /// Claude Code processes running (one per open session).
    pub processes: u32,
    /// Their working set, bytes.
    pub claude_ram: u64,
    pub ram_used: u64,
    pub ram_total: u64,
}

impl Stats {
    pub fn agents(&self) -> u32 {
        self.sessions + self.subagents
    }
}

/// Gathers everything. Runs on a worker thread: it touches the disk.
pub fn collect(config_dirs: &[PathBuf]) -> Stats {
    let (sessions, subagents) = count_active(config_dirs, SystemTime::now(), ACTIVE_SECS);
    let (processes, claude_ram) = claude_processes();
    let (ram_used, ram_total) = memory();
    Stats { sessions, subagents, processes, claude_ram, ram_used, ram_total }
}

/// Every Claude Code config folder worth scanning: the given ones plus each
/// `%USERPROFILE%\.claude*` folder that holds transcripts, without duplicates.
pub fn config_dirs(known: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = known.to_vec();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        if let Ok(rd) = std::fs::read_dir(home) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_lowercase();
                if name.starts_with(".claude") && e.path().join("projects").is_dir() {
                    dirs.push(e.path());
                }
            }
        }
    }
    // Several config folders can share one `projects` folder through a link
    // (e.g. `.claude-work\projects` -> `.claude\projects`): compare where it
    // really is, so no transcript is counted twice.
    let norm = |p: &Path| {
        let projects = p.join("projects");
        let real = std::fs::canonicalize(&projects).unwrap_or(projects);
        real.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
    };
    let mut seen = Vec::new();
    dirs.retain(|d| {
        let n = norm(d);
        if seen.contains(&n) {
            false
        } else {
            seen.push(n);
            true
        }
    });
    dirs
}

/// (sessions, subagents) with a transcript written in the last `secs`.
fn count_active(config_dirs: &[PathBuf], now: SystemTime, secs: u64) -> (u32, u32) {
    let since = now - Duration::from_secs(secs);
    let recent = |e: &std::fs::DirEntry| -> bool {
        e.file_name().to_string_lossy().ends_with(".jsonl")
            && e.metadata().ok().and_then(|m| m.modified().ok()).is_some_and(|t| t >= since)
    };
    let (mut sessions, mut subagents) = (0, 0);
    for dir in config_dirs {
        let Ok(projects) = std::fs::read_dir(dir.join("projects")) else { continue };
        for project in projects.flatten() {
            let Ok(entries) = std::fs::read_dir(project.path()) else { continue };
            for e in entries.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_file() {
                    if recent(&e) {
                        sessions += 1;
                    }
                } else if ft.is_dir() {
                    let Ok(subs) = std::fs::read_dir(e.path().join("subagents")) else { continue };
                    subagents += subs.flatten().filter(|s| recent(s)).count() as u32;
                }
            }
        }
    }
    (sessions, subagents)
}

/// Claude Code processes (`claude.exe`) and their combined working set.
/// Leaves out the Claude desktop app, which has the same file name.
fn claude_processes() -> (u32, u64) {
    let (mut count, mut bytes) = (0u32, 0u64);
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return (0, 0);
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut pe) != 0;
        while ok {
            let len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
            let name = String::from_utf16_lossy(&pe.szExeFile[..len]);
            if name.eq_ignore_ascii_case("claude.exe") {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pe.th32ProcessID);
                if h.is_null() {
                    count += 1;
                } else {
                    let mut buf = [0u16; 1024];
                    let mut n = buf.len() as u32;
                    let path = if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut n) != 0 {
                        String::from_utf16_lossy(&buf[..n as usize]).to_lowercase()
                    } else {
                        String::new()
                    };
                    if !is_desktop_app(&path) {
                        count += 1;
                        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
                        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
                        if K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0 {
                            bytes += pmc.WorkingSetSize as u64;
                        }
                    }
                    CloseHandle(h);
                }
            }
            ok = Process32NextW(snap, &mut pe) != 0;
        }
        CloseHandle(snap);
    }
    (count, bytes)
}

/// The Claude desktop app's own processes (installer or Store version).
fn is_desktop_app(path_lower: &str) -> bool {
    path_lower.contains("\\anthropicclaude\\") || path_lower.contains("\\windowsapps\\")
}

/// (used, total) physical memory in bytes, as Task Manager counts it.
fn memory() -> (u64, u64) {
    unsafe {
        let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) == 0 {
            return (0, 0);
        }
        (ms.ullTotalPhys - ms.ullAvailPhys, ms.ullTotalPhys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_recent_sessions_and_subagents() {
        let root = std::env::temp_dir().join(format!("cuw-sys-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("projects").join("C--proj");
        std::fs::create_dir_all(proj.join("s1").join("subagents")).unwrap();
        std::fs::create_dir_all(proj.join("s2").join("subagents")).unwrap();
        for f in [
            proj.join("s1.jsonl"),
            proj.join("s2.jsonl"),
            proj.join("s1").join("subagents").join("agent-a.jsonl"),
            proj.join("s1").join("subagents").join("agent-b.jsonl"),
            proj.join("s2").join("subagents").join("agent-c.jsonl"),
            proj.join("s1").join("subagents").join("agent-a.meta.json"),
        ] {
            std::fs::write(f, "{}\n").unwrap();
        }
        let dirs = [root.clone()];
        // Just written: all count, the .json file never does.
        assert_eq!(count_active(&dirs, SystemTime::now(), ACTIVE_SECS), (2, 3));
        // Ten minutes later nothing is recent any more.
        let later = SystemTime::now() + Duration::from_secs(600);
        assert_eq!(count_active(&dirs, later, ACTIVE_SECS), (0, 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_is_sane() {
        let (used, total) = memory();
        assert!(total > 0 && used <= total);
    }

    #[test]
    fn desktop_app_is_not_claude_code() {
        assert!(is_desktop_app("c:\\users\\x\\appdata\\local\\anthropicclaude\\app-1.0\\claude.exe"));
        assert!(!is_desktop_app(
            "c:\\users\\x\\.vscode\\extensions\\anthropic.claude-code-2.1.332-win32-x64\\resources\\native-binary\\claude.exe"
        ));
    }
}
