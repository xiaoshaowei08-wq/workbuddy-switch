//! 切号端口守护：切号前记下 WorkBuddy 拉起的监听服务，切完客户端后自动拉回。
//!
//! 背景：切号必须关闭 WorkBuddy（`switch::close_workbuddy`），而集成终端里的
//! `npm run dev` / `python -m http.server` 等进程挂在客户端进程树上，客户端退出时
//! 会被连带回收。用户不得不在每次切号后手动再启动一遍。
//!
//! 契约：
//! - 快照只收「监听 TCP 端口、且祖先进程属于 WorkBuddy 包内」的**包外**进程；
//!   包内进程（sandbox-center 等）由客户端自己重启，不重复拉起。
//! - 自动快照是「当前活着的端口」的权威视图；上次快照里已经停掉的端口不会复活。
//! - `extra_ports` 里的端口视为用户手动保护，即使当前没监听也保留命令供下次恢复。
//! - 恢复用独立进程组 + 日志重定向拉起，彻底脱离客户端进程树；恢复失败只进报告，
//!   不阻断切号。切号中途失败也会尝试恢复（进程可能已经被关掉了）。
//! - macOS / Linux 使用 `lsof` + `ps` 探针；其它平台返回 supported=false 并跳过。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::modules::{config, process};
use crate::modules::variant::WbVariant;

/// 单条被守护的监听服务。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardEntry {
    /// `地址|端口`，同一网卡+端口唯一。
    pub id: String,
    pub address: String,
    pub port: u16,
    /// `ps` 拿到的完整命令行；恢复时经 `/bin/sh -c "exec …"` 执行。
    pub command: String,
    /// 原进程 cwd（`lsof -d cwd`）；缺失时落到守护进程自己的 cwd。
    pub cwd: Option<String>,
    pub pid: u32,
    /// `auto` = 从 WorkBuddy 进程树自动发现；`manual` = extra_ports 保护。
    pub source: String,
    pub enabled: bool,
    pub captured_at: String,
}

impl Default for GuardEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            address: "*".to_string(),
            port: 0,
            command: String::new(),
            cwd: None,
            pid: 0,
            source: "auto".to_string(),
            enabled: true,
            captured_at: String::new(),
        }
    }
}

/// 持久化配置：`~/.wb-switch/port_guard.json`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PortGuardConfig {
    pub enabled: bool,
    /// 用户手动指定要保护的端口，即使发现不到进程树关系也会快照/恢复。
    pub extra_ports: Vec<u16>,
    pub entries: Vec<GuardEntry>,
    pub last_snapshot_at: Option<String>,
    pub last_restore_at: Option<String>,
}

impl Default for PortGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            extra_ports: Vec::new(),
            entries: Vec::new(),
            last_snapshot_at: None,
            last_restore_at: None,
        }
    }
}

/// 恢复失败的单项说明。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GuardFailure {
    pub address: String,
    pub port: u16,
    pub error: String,
}

/// 快照/恢复报告；同时写进切号结果的 `portGuard` 字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PortGuardReport {
    /// `snapshot` / `restore` / `disabled` / `unsupported`
    pub action: String,
    pub supported: bool,
    pub enabled: bool,
    pub reason: Option<String>,
    pub captured: Vec<String>,
    pub restored: Vec<String>,
    pub still_running: Vec<String>,
    pub failed: Vec<GuardFailure>,
}

impl PortGuardReport {
    fn skipped(action: &str, supported: bool, enabled: bool, reason: &str) -> Self {
        Self {
            action: action.to_string(),
            supported,
            enabled,
            reason: Some(reason.to_string()),
            ..Default::default()
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Listener {
    pid: u32,
    address: String,
    port: u16,
}

#[derive(Debug, Clone, Default)]
struct ProcInfo {
    ppid: u32,
    command: String,
}

fn entry_label(address: &str, port: u16) -> String {
    format!("{address}:{port}")
}

/// 当前平台是否具备自动恢复能力（探针 + 独立进程组）。
pub fn supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

pub fn load_config() -> PortGuardConfig {
    let path = config::port_guard_config_file();
    let Ok(text) = std::fs::read_to_string(path) else {
        return PortGuardConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_config(cfg: &PortGuardConfig) -> Result<(), String> {
    let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(config::store_dir()).map_err(|e| e.to_string())?;
    config::atomic_write(&config::port_guard_config_file(), &text).map_err(|e| e.to_string())
}

/// 设置页读取的状态摘要。
pub fn status() -> Value {
    let cfg = load_config();
    json!({
        "enabled": cfg.enabled,
        "supported": supported(),
        "extraPorts": cfg.extra_ports,
        "entries": cfg.entries.iter().map(|e| json!({
            "address": e.address,
            "port": e.port,
            "command": e.command,
            "cwd": e.cwd,
            "pid": e.pid,
            "source": e.source,
            "enabled": e.enabled,
        })).collect::<Vec<_>>(),
        "lastSnapshotAt": cfg.last_snapshot_at,
        "lastRestoreAt": cfg.last_restore_at,
        "logDir": config::store_dir().join("port-guard-logs").to_string_lossy(),
    })
}

pub fn set_enabled(enabled: bool) -> Value {
    let mut cfg = load_config();
    cfg.enabled = enabled;
    let _ = save_config(&cfg);
    status()
}

/// 设置页「立即记录」：抓取所有档位的 WorkBuddy 进程树，不依赖当前切号账号。
pub fn snapshot_now() -> Value {
    let mut pids = HashSet::new();
    #[cfg(target_os = "macos")]
    for variant in WbVariant::ALL {
        pids.extend(process::macos_workbuddy_bundle_pids(variant));
    }
    snapshot_with_pids(pids).to_value()
}

/// 切号链路调用：只认目标档位的 WorkBuddy 进程树。
pub fn snapshot(variant: WbVariant) -> PortGuardReport {
    let mut pids = HashSet::new();
    #[cfg(target_os = "macos")]
    pids.extend(process::macos_workbuddy_bundle_pids(variant));
    snapshot_with_pids(pids)
}

fn snapshot_with_pids(workbuddy_pids: HashSet<u32>) -> PortGuardReport {
    let mut cfg = load_config();
    if !supported() {
        return PortGuardReport::skipped(
            "snapshot",
            false,
            cfg.enabled,
            "当前平台暂不支持端口自动恢复",
        );
    }
    if !cfg.enabled {
        return PortGuardReport::skipped("snapshot", true, false, "端口守护已关闭");
    }

    let listeners = collect_listeners();
    let table = process_table();
    let entries = build_entries(&listeners, &table, &workbuddy_pids, &cfg, &collect_cwd);

    let captured: Vec<String> = entries
        .iter()
        .map(|e| entry_label(&e.address, e.port))
        .collect();
    cfg.entries = entries;
    cfg.last_snapshot_at = Some(config::utc_iso());
    if let Err(error) = save_config(&cfg) {
        eprintln!("[port-guard] 保存快照失败: {error}");
    }

    PortGuardReport {
        action: "snapshot".to_string(),
        supported: true,
        enabled: true,
        captured,
        ..Default::default()
    }
}

/// 纯函数：从监听表 + 进程表构造快照条目。`cwd_of` 由调用方注入便于单测。
fn build_entries(
    listeners: &[Listener],
    table: &HashMap<u32, ProcInfo>,
    workbuddy_pids: &HashSet<u32>,
    cfg: &PortGuardConfig,
    cwd_of: impl Fn(u32) -> Option<String>,
) -> Vec<GuardEntry> {
    let previous: HashMap<&str, &GuardEntry> = cfg
        .entries
        .iter()
        .map(|e| (e.id.as_str(), e))
        .collect();
    let now = config::utc_iso();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for listener in listeners {
        // 包内进程由客户端自己重启，不进快照。
        if workbuddy_pids.contains(&listener.pid) {
            continue;
        }
        let manual = cfg.extra_ports.contains(&listener.port);
        if !manual && !is_descendant(listener.pid, table, workbuddy_pids) {
            continue;
        }
        let id = format!("{}|{}", listener.address, listener.port);
        if !seen.insert(id.clone()) {
            continue;
        }
        let command = table
            .get(&listener.pid)
            .map(|info| info.command.clone())
            .unwrap_or_default();
        let command = if command.trim().is_empty() {
            previous
                .get(id.as_str())
                .map(|e| e.command.clone())
                .unwrap_or_default()
        } else {
            command
        };
        let cwd = cwd_of(listener.pid).or_else(|| {
            previous
                .get(id.as_str())
                .and_then(|e| e.cwd.clone())
        });
        out.push(GuardEntry {
            id,
            address: listener.address.clone(),
            port: listener.port,
            command,
            cwd,
            pid: listener.pid,
            source: if manual { "manual" } else { "auto" }.to_string(),
            enabled: true,
            captured_at: now.clone(),
        });
    }

    // 手动保护的端口即使当前没在监听也保留上次命令，下次切号仍能拉起。
    for entry in &cfg.entries {
        if entry.source != "manual" || !cfg.extra_ports.contains(&entry.port) {
            continue;
        }
        if seen.contains(&entry.id) || entry.command.trim().is_empty() {
            continue;
        }
        seen.insert(entry.id.clone());
        out.push(entry.clone());
    }

    out
}

/// 进程 pid 是否（直接或间接）属于目标集合。
fn is_descendant(pid: u32, table: &HashMap<u32, ProcInfo>, targets: &HashSet<u32>) -> bool {
    let mut current = pid;
    for _ in 0..64 {
        if targets.contains(&current) {
            return true;
        }
        let Some(info) = table.get(&current) else {
            return false;
        };
        if info.ppid == 0 || info.ppid == current {
            return false;
        }
        current = info.ppid;
    }
    false
}

/// 切完客户端后恢复端口。无论前面的切号是否成功都调用：进程可能已经被关掉了。
pub fn restore() -> PortGuardReport {
    let mut cfg = load_config();
    if !supported() {
        return PortGuardReport::skipped(
            "restore",
            false,
            cfg.enabled,
            "当前平台暂不支持端口自动恢复",
        );
    }
    if !cfg.enabled {
        return PortGuardReport::skipped("restore", true, false, "端口守护已关闭");
    }

    let mut report = PortGuardReport {
        action: "restore".to_string(),
        supported: true,
        enabled: true,
        ..Default::default()
    };
    let mut updated = Vec::new();
    for entry in &cfg.entries {
        if !entry.enabled {
            continue;
        }
        let label = entry_label(&entry.address, entry.port);
        if port_listening(entry.port) {
            report.still_running.push(label);
            updated.push(entry.clone());
            continue;
        }
        if entry.command.trim().is_empty() {
            report.failed.push(GuardFailure {
                address: entry.address.clone(),
                port: entry.port,
                error: "快照里没有可用命令，请在服务运行时重新记录".to_string(),
            });
            updated.push(entry.clone());
            continue;
        }
        match spawn_detached(entry) {
            Ok(pid) => {
                let mut next = entry.clone();
                next.pid = pid;
                if wait_for_port(entry.port, Duration::from_secs(8)) {
                    report.restored.push(label);
                } else {
                    report.failed.push(GuardFailure {
                        address: entry.address.clone(),
                        port: entry.port,
                        error: "进程已拉起，但 8 秒内未监听端口，请查看 port-guard-logs".to_string(),
                    });
                }
                updated.push(next);
            }
            Err(error) => {
                report.failed.push(GuardFailure {
                    address: entry.address.clone(),
                    port: entry.port,
                    error,
                });
                updated.push(entry.clone());
            }
        }
    }
    cfg.entries = updated;
    cfg.last_restore_at = Some(config::utc_iso());
    if let Err(error) = save_config(&cfg) {
        eprintln!("[port-guard] 保存恢复结果失败: {error}");
    }
    report
}

// ---------------------------------------------------------------------------
// 系统探针
// ---------------------------------------------------------------------------

fn collect_listeners() -> Vec<Listener> {
    #[cfg(unix)]
    {
        let out = process::run_cmd_timeout(
            "lsof",
            &["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcfn"],
            8,
        );
        let Some(out) = out else {
            return Vec::new();
        };
        parse_lsof_listeners(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

fn process_table() -> HashMap<u32, ProcInfo> {
    #[cfg(unix)]
    {
        let out = process::run_cmd_timeout("ps", &["-axww", "-o", "pid=,ppid=,command="], 8);
        let Some(out) = out else {
            return HashMap::new();
        };
        parse_ps_table(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(unix))]
    {
        HashMap::new()
    }
}

fn collect_cwd(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        let pid_s = pid.to_string();
        let out = process::run_cmd_timeout(
            "lsof",
            &["-nP", "-a", "-p", pid_s.as_str(), "-d", "cwd", "-F", "n"],
            5,
        )?;
        parse_lsof_cwd(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

fn port_listening(port: u16) -> bool {
    #[cfg(unix)]
    {
        let port_filter = format!("-iTCP:{port}");
        let out = process::run_cmd_timeout(
            "lsof",
            &["-nP", port_filter.as_str(), "-sTCP:LISTEN", "-F", "n"],
            5,
        );
        out.is_some_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line.starts_with('n'))
        })
    }
    #[cfg(not(unix))]
    {
        let _ = port;
        false
    }
}

fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if port_listening(port) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// 独立进程组拉起，stdout/stderr 写日志，避免服务随客户端退出。
#[cfg(unix)]
fn spawn_detached(entry: &GuardEntry) -> Result<u32, String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let log_dir = config::store_dir().join("port-guard-logs");
    std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
    let log_path = log_dir.join(format!("{}-{}.log", entry.address.replace([':', '/'], "_"), entry.port));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("打开日志失败: {e}"))?;

    let script = match entry.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()) {
        Some(cwd) => format!("cd {} && exec {}", shell_quote(cwd), entry.command),
        None => format!("exec {}", entry.command),
    };
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(script);
    command.stdin(Stdio::null());
    command.stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?));
    command.stderr(Stdio::from(log));
    // 新进程组：客户端退出时对终端前台进程组发的 SIGHUP 不会命中这里。
    command.process_group(0);
    let child = command.spawn().map_err(|e| format!("启动失败: {e}"))?;
    Ok(child.id())
}

#[cfg(not(unix))]
fn spawn_detached(_entry: &GuardEntry) -> Result<u32, String> {
    Err("当前平台暂不支持端口自动恢复".to_string())
}

// ---------------------------------------------------------------------------
// 纯解析函数（单测覆盖）
// ---------------------------------------------------------------------------

/// `ps -axww -o pid=,ppid=,command=` 输出 → pid → (ppid, 完整命令行)。
fn parse_ps_table(stdout: &str) -> HashMap<u32, ProcInfo> {
    let mut out = HashMap::new();
    for line in stdout.lines() {
        let line = line.trim_start();
        let Some((pid_s, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_s.trim().parse::<u32>() else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((ppid_s, command)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(ppid) = ppid_s.trim().parse::<u32>() else {
            continue;
        };
        let command = command.trim().to_string();
        if command.is_empty() {
            continue;
        }
        out.insert(pid, ProcInfo { ppid, command });
    }
    out
}

/// `lsof -F pcfn` 输出 → 监听端点列表（按 pid 去重）。
fn parse_lsof_listeners(stdout: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    let mut current_pid = None;
    let mut seen = HashSet::new();
    for line in stdout.lines() {
        if let Some(pid_s) = line.strip_prefix('p') {
            current_pid = pid_s.trim().parse::<u32>().ok();
            continue;
        }
        if let Some(endpoint) = line.strip_prefix('n') {
            let Some(pid) = current_pid else { continue };
            let Some((address, port)) = parse_endpoint(endpoint) else {
                continue;
            };
            let key = (pid, address.clone(), port);
            if seen.insert(key) {
                out.push(Listener { pid, address, port });
            }
        }
    }
    out
}

/// lsof 端点格式：`127.0.0.1:3000`、`[::1]:3000`、`*:5173`、`:8080`。
fn parse_endpoint(raw: &str) -> Option<(String, u16)> {
    let s = raw.trim().trim_end_matches("(LISTEN)").trim();
    let ipv6 = s.starts_with('[');
    let (host, port_s) = if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let after = &rest[end + 1..];
        let port_s = after.strip_prefix(':')?;
        (&rest[..end], port_s)
    } else {
        let idx = s.rfind(':')?;
        (&s[..idx], &s[idx + 1..])
    };
    let port = port_s.trim().parse::<u16>().ok()?;
    let address = match host.trim() {
        "" | "*" | "0.0.0.0" | "::" => "*".to_string(),
        other if ipv6 => format!("[{other}]"),
        other => other.to_string(),
    };
    Some((address, port))
}

fn parse_lsof_cwd(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `/bin/sh -c` 里安全引用路径。
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// 单测：解析与判定，不碰真实进程
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_table_with_full_command() {
        let stdout = concat!(
            "  100 1 /sbin/launchd\n",
            "  200 100 /Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --flag\n",
            "  300 200 /bin/zsh -c npm run dev\n",
            "  400 300 /usr/bin/node node_modules/.bin/vite --host 127.0.0.1\n",
        );
        let table = parse_ps_table(stdout);
        assert_eq!(table[&200].ppid, 100);
        assert_eq!(
            table[&200].command,
            "/Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --flag"
        );
        assert_eq!(
            table[&400].command,
            "/usr/bin/node node_modules/.bin/vite --host 127.0.0.1"
        );
    }

    #[test]
    fn parses_lsof_listeners() {
        let stdout = concat!(
            "p300\ncnode\nf22\nn127.0.0.1:5173\n",
            "p400\ncnode\nf18\nn[::1]:3000\n",
            "p500\ncwb-switch\nf6\nn127.0.0.1:57890\n",
        );
        let parsed = parse_lsof_listeners(stdout);
        let got: Vec<(u32, &str, u16)> = parsed
            .iter()
            .map(|l| (l.pid, l.address.as_str(), l.port))
            .collect();
        assert_eq!(
            got,
            vec![(300, "127.0.0.1", 5173), (400, "[::1]", 3000), (500, "127.0.0.1", 57890)]
        );
    }

    #[test]
    fn endpoint_normalizes_wildcard_and_ipv6() {
        assert_eq!(parse_endpoint("127.0.0.1:3000"), Some(("127.0.0.1".into(), 3000)));
        assert_eq!(parse_endpoint("[::1]:5173"), Some(("[::1]".into(), 5173)));
        assert_eq!(parse_endpoint("*:8080"), Some(("*".into(), 8080)));
        assert_eq!(parse_endpoint(":8080"), Some(("*".into(), 8080)));
        assert_eq!(parse_endpoint("0.0.0.0:80"), Some(("*".into(), 80)));
        assert_eq!(parse_endpoint("not-a-port"), None);
    }

    #[test]
    fn descendant_walks_parent_chain_and_stops_at_root() {
        let table = parse_ps_table(concat!(
            "1 0 /sbin/launchd\n",
            "10 1 /Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy\n",
            "11 10 /bin/zsh -c npm run dev\n",
            "12 11 node vite\n",
            "20 1 node unrelated\n",
        ));
        let targets: HashSet<u32> = [10].into_iter().collect();
        assert!(is_descendant(12, &table, &targets));
        assert!(is_descendant(11, &table, &targets));
        assert!(!is_descendant(20, &table, &targets));
        assert!(!is_descendant(999, &table, &targets));
    }

    #[test]
    fn build_entries_excludes_app_internal_and_keeps_manual() {
        let table = parse_ps_table(concat!(
            "10 1 /Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy\n",
            "11 10 /Applications/WorkBuddy.app/Contents/Resources/sandbox-center\n",
            "12 10 /bin/zsh -c npm run dev\n",
            "13 12 node vite\n",
            "20 1 python3 -m http.server 8765\n",
        ));
        let wb: HashSet<u32> = [10, 11].into_iter().collect();
        let listeners = vec![
            Listener { pid: 11, address: "127.0.0.1".into(), port: 55969 }, // 包内：跳过
            Listener { pid: 13, address: "127.0.0.1".into(), port: 5173 },  // 子进程：收
            Listener { pid: 20, address: "*".into(), port: 8765 },           // 手动：收
        ];
        let mut cfg = PortGuardConfig::default();
        cfg.extra_ports.extend([8765, 9000]);
        cfg.entries.push(GuardEntry {
            id: "*|9000".into(),
            address: "*".into(),
            port: 9000,
            command: "node server.js".into(),
            source: "manual".into(),
            ..Default::default()
        });
        let entries = build_entries(&listeners, &table, &wb, &cfg, |_| None);
        let ports: Vec<u16> = entries.iter().map(|e| e.port).collect();
        assert_eq!(ports, vec![5173, 8765, 9000]);
        assert!(entries.iter().all(|e| e.port != 55969));
        assert_eq!(entries[0].command, "node vite");
        assert_eq!(entries[1].source, "manual");
    }

    #[test]
    fn config_default_is_enabled_and_tolerates_garbage() {
        let cfg: PortGuardConfig = serde_json::from_str("{ bad json").unwrap_or_default();
        assert!(cfg.enabled);
        assert!(cfg.entries.is_empty());
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_quote("/tmp/o'brien"), "'/tmp/o'\\''brien'");
    }

    #[test]
    fn parses_lsof_cwd() {
        assert_eq!(parse_lsof_cwd("p12\nfcwd\nn/Users/me/project\n"), Some("/Users/me/project".into()));
        assert_eq!(parse_lsof_cwd("p12\nfcwd\n"), None);
    }
}
