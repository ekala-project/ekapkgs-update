//! This machine's identity and its processes, for owner records (sessions,
//! worktrees) that must tell a live owner from a gone one.

/// Hostname of this machine (`None` when it cannot be read).
pub fn current_host() -> Option<String> {
    ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
}

/// Whether process `pid` exists on this machine; `None` without procfs.
pub fn pid_alive(pid: i64) -> Option<bool> {
    if !std::path::Path::new("/proc/self").exists() {
        return None;
    }
    Some(std::path::Path::new(&format!("/proc/{pid}")).exists())
}
