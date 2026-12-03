//! Network interface and default-gateway probes (todo.md P3 214,
//! probe-survey.md §26: link status up/down via /sys/class/net operstate;
//! the default gateway via /proc/net/route).
//!
//! Observation-only: an interface that is missing or administratively down
//! is Unhealthy (a fact), an interface we cannot query at all is
//! Unreachable (§3.2). Windows paths run `netsh`/`route` under the hardened
//! runner with fixture-verified parsers kept in sync with custos-platform.

use crate::config::required_str;
use crate::{Probe, ProbeReport};
use custos_model::{HealthStatus, Resource};
use std::time::Duration;

const TOOL_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(windows)]
const TOOL_OUTPUT_CAP: usize = 32 * 1024;

/// One network interface probe: `interface` is the OS-level name.
#[derive(Debug, Clone)]
pub struct NetifProbe {
    pub interface: String,
}

/// Builds from `[resources.probe]` (`interface` required).
pub fn from_config(config: &serde_json::Value) -> Result<NetifProbe, String> {
    let interface = required_str(config, "interface")
        .ok_or("`probe.interface` is required for network-interface resources")?;
    Ok(NetifProbe {
        interface: interface.to_owned(),
    })
}

impl Probe for NetifProbe {
    fn name(&self) -> &'static str {
        "network-interface"
    }

    fn probe(&self, resource: &Resource) -> ProbeReport {
        let report = |succeeded, status, observation: String| ProbeReport {
            resource_id: resource.id.clone(),
            probe_name: self.name().to_owned(),
            succeeded,
            status,
            observation,
        };
        match interface_state(&self.interface) {
            Ok(InterfaceState::Up) => report(
                true,
                HealthStatus::Healthy,
                format!("interface {} is up", self.interface),
            ),
            Ok(InterfaceState::Down) => report(
                false,
                HealthStatus::Unhealthy,
                format!("interface {} is down", self.interface),
            ),
            Ok(InterfaceState::NotFound) => report(
                false,
                HealthStatus::Unhealthy,
                format!("interface {} does not exist", self.interface),
            ),
            Err(err) => report(
                false,
                HealthStatus::Unreachable,
                format!("cannot query interface state: {err}"),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InterfaceState {
    Up,
    Down,
    NotFound,
}

#[cfg(target_os = "linux")]
fn interface_state(interface: &str) -> Result<InterfaceState, String> {
    match std::fs::read_to_string(format!("/sys/class/net/{interface}/operstate")) {
        Ok(operstate) => match operstate.trim() {
            "up" | "unknown" => Ok(InterfaceState::Up),
            // dormant / lowerlayerdown / notpresent: administratively or
            // physically down — a fact about this interface.
            _ => Ok(InterfaceState::Down),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(InterfaceState::NotFound),
        Err(err) => Err(err.to_string()),
    }
}

#[cfg(windows)]
fn interface_state(interface: &str) -> Result<InterfaceState, String> {
    use crate::exec::{run_controlled, ExecResult};
    let owned = [
        "netsh".to_owned(),
        "interface".to_owned(),
        "show".to_owned(),
        "interface".to_owned(),
    ];
    match run_controlled(&owned, TOOL_TIMEOUT, TOOL_OUTPUT_CAP) {
        ExecResult::Succeeded { stdout, .. } => {
            Ok(match parse_netsh_interface_state(&stdout, interface) {
                Some(true) => InterfaceState::Up,
                Some(false) => InterfaceState::Down,
                None => InterfaceState::NotFound,
            })
        }
        ExecResult::Failed { stderr, stdout, .. } => Err(format!(
            "netsh failed: {}",
            stderr
                .trim()
                .is_empty()
                .then(|| stdout.trim())
                .unwrap_or(stderr.trim())
        )),
        ExecResult::TimedOut => Err("netsh timed out".into()),
        ExecResult::StartFailed(err) => Err(err),
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn interface_state(interface: &str) -> Result<InterfaceState, String> {
    // Not faking support (§11.1): no interface query on this host.
    Err(format!(
        "interface state query is unsupported on this platform (interface {interface})"
    ))
}

/// Localized `Admin State` / `State` values, kept in sync with
/// custos-platform/src/windows.rs (R12: en/zh-CN-only matching reported
/// every interface down on ja/fr/de/ko systems).
const NETSH_ADMIN_ENABLED: [&str; 12] = [
    "Enabled",
    "已启用",
    "有効",
    "Activé",
    "Aktiviert",
    "Habilitado",
    "Включено",
    "Abilitato",
    "Ativado",
    "사용",
    "Włączone",
    "Etkin",
];
const NETSH_ADMIN_DISABLED: [&str; 12] = [
    "Disabled",
    "已禁用",
    "無効",
    "Désactivé",
    "Deaktiviert",
    "Deshabilitado",
    "Отключено",
    "Disabilitato",
    "Desativado",
    "사용 안 함",
    "Wyłączone",
    "Devre dışı",
];
const NETSH_STATE_CONNECTED: [&str; 12] = [
    "Connected",
    "已连接",
    "接続済み",
    "Connecté",
    "Verbunden",
    "Conectado",
    "Подключено",
    "Connesso",
    "Conectado",
    "연결됨",
    "Połączone",
    "Bağlı",
];
const NETSH_STATE_DISCONNECTED: [&str; 12] = [
    "Disconnected",
    "已断开",
    "切断済み",
    "Déconnecté",
    "Getrennt",
    "Desconectado",
    "Отключено",
    "Disconnesso",
    "Desconectado",
    "연결 안 됨",
    "Rozłączone",
    "Bağlantı kesildi",
];

/// Splits a `netsh interface show interface` row into column cells. A run
/// of two or more spaces separates cells; a single space stays inside a
/// cell so localized multi-word values (the Korean and Turkish "disabled"
/// forms quoted in the fixture arrays)
/// are one cell. Same shape as custos-platform/src/windows.rs.
fn netsh_cells(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == ' ' {
            let mut run = 1;
            while let Some(&' ') = chars.peek() {
                chars.next();
                run += 1;
            }
            if run >= 2 {
                if !current.is_empty() {
                    cells.push(std::mem::take(&mut current));
                }
            } else if !current.is_empty() {
                current.push(' ');
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        cells.push(current);
    }
    cells
}

/// True when the row for `interface` reports Enabled+Connected. Parser
/// shape matches custos-platform's `parse_netsh_interfaces`; pure and
/// always compiled so fixtures run on any host.
pub fn parse_netsh_interface_state(output: &str, interface: &str) -> Option<bool> {
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Admin State") || trimmed.contains("Loopback")
        {
            continue;
        }
        // Admin State and State are matched per column (never guessed);
        // a row whose cells are not recognized is skipped, not fatal:
        // the old `?`/contains form reported a live interface as NotFound
        // on a malformed row and down on every localized one (R9 + R12).
        let cells = netsh_cells(trimmed);
        let (Some(admin), Some(state)) = (cells.first(), cells.get(1)) else {
            continue;
        };
        let admin_enabled = match (
            NETSH_ADMIN_ENABLED.contains(&admin.as_str()),
            NETSH_ADMIN_DISABLED.contains(&admin.as_str()),
        ) {
            (true, _) => true,
            (_, true) => false,
            (false, false) => continue,
        };
        let connected = match (
            NETSH_STATE_CONNECTED.contains(&state.as_str()),
            NETSH_STATE_DISCONNECTED.contains(&state.as_str()),
        ) {
            (true, _) => true,
            (_, true) => false,
            (false, false) => continue,
        };
        let Some(name) = cells.last() else {
            continue;
        };
        if name == interface {
            return Some(admin_enabled && connected);
        }
    }
    None
}

/// One default-gateway probe: a usable default route must exist (and the
/// gateway may optionally be reached by TCP).
#[derive(Debug, Clone)]
pub struct GatewayProbe {
    /// When set, TCP-connect to the gateway on this port in addition to
    /// requiring the default route.
    pub connect_port: Option<u16>,
}

/// Builds from `[resources.probe]` (`connect_port` optional).
pub fn gateway_from_config(config: &serde_json::Value) -> Result<GatewayProbe, String> {
    let port = match config["connect_port"].as_u64() {
        None => None,
        Some(port) => {
            Some(u16::try_from(port).map_err(|_| "`probe.connect_port` must be 0..=65535")?)
        }
    };
    if let Some(port) = port {
        if port == 0 {
            return Err("`probe.connect_port` must be non-zero".into());
        }
    }
    Ok(GatewayProbe { connect_port: port })
}

impl Probe for GatewayProbe {
    fn name(&self) -> &'static str {
        "default-gateway"
    }

    fn probe(&self, resource: &Resource) -> ProbeReport {
        let report = |succeeded, status, observation: String| ProbeReport {
            resource_id: resource.id.clone(),
            probe_name: self.name().to_owned(),
            succeeded,
            status,
            observation,
        };
        let gateway = match default_gateway() {
            Ok(Some(gateway)) => gateway,
            Ok(None) => {
                return report(
                    false,
                    HealthStatus::Unhealthy,
                    "no default route configured".into(),
                )
            }
            Err(err) => {
                return report(
                    false,
                    HealthStatus::Unreachable,
                    format!("cannot query routes: {err}"),
                )
            }
        };
        if let Some(port) = self.connect_port {
            return match tcp_reachable(&gateway, port) {
                Ok(true) => report(
                    true,
                    HealthStatus::Healthy,
                    format!("gateway {gateway} reachable on {port}"),
                ),
                Ok(false) => report(
                    false,
                    HealthStatus::Unreachable,
                    format!("gateway {gateway} did not answer on {port}"),
                ),
                Err(err) => report(
                    false,
                    HealthStatus::Unreachable,
                    format!("cannot probe gateway {gateway}: {err}"),
                ),
            };
        }
        report(
            true,
            HealthStatus::Healthy,
            format!("default gateway {gateway} present"),
        )
    }
}

fn tcp_reachable(host: &str, port: u16) -> Result<bool, String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "gateway has no address".to_string())?;
    match TcpStream::connect_timeout(&addr, TOOL_TIMEOUT) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

#[cfg(target_os = "linux")]
fn default_gateway() -> Result<Option<String>, String> {
    let table = std::fs::read_to_string("/proc/net/route").map_err(|e| e.to_string())?;
    Ok(parse_proc_route_default_gateway(&table).map(|(_, gateway)| gateway))
}

#[cfg(windows)]
fn default_gateway() -> Result<Option<String>, String> {
    use crate::exec::{run_controlled, ExecResult};
    let owned = ["route".to_owned(), "print".to_owned(), "-4".to_owned()];
    match run_controlled(&owned, TOOL_TIMEOUT, TOOL_OUTPUT_CAP) {
        ExecResult::Succeeded { stdout, .. } => Ok(parse_route_print_default_gateway(&stdout)),
        other => Err(format!("route print failed: {other:?}")),
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn default_gateway() -> Result<Option<String>, String> {
    Err("default gateway query is unsupported on this platform".into())
}

/// `/proc/net/route` (little-endian hex gateway) → (iface, dotted quad).
/// Same parser shape as custos-platform's; pure for fixture tests.
pub fn parse_proc_route_default_gateway(table: &str) -> Option<(String, String)> {
    let mut best: Option<(u32, String, String)> = None;
    for line in table.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let iface = fields.next()?.to_owned();
        let destination = fields.next()?;
        let gateway_hex = fields.next()?;
        let _flags = fields.next();
        let _refcnt = fields.next();
        let _use = fields.next();
        let metric: u32 = fields.next()?.parse().ok()?;
        if destination != "00000000" || gateway_hex == "00000000" {
            continue;
        }
        if best.is_none() || metric < best.as_ref().unwrap().0 {
            best = Some((metric, iface, gateway_hex.to_owned()));
        }
    }
    let (_, iface, hex) = best?;
    let value = u32::from_str_radix(&hex, 16).ok()?;
    Some((
        iface,
        format!(
            "{}.{}.{}.{}",
            value & 0xff,
            (value >> 8) & 0xff,
            (value >> 16) & 0xff,
            (value >> 24) & 0xff
        ),
    ))
}

/// `route print -4` → default gateway (mask 0.0.0.0).
pub fn parse_route_print_default_gateway(output: &str) -> Option<String> {
    for line in output.lines() {
        // Only the Active Routes section carries the *live* default
        // gateway. `route print -4` keeps a configured default gateway in
        // the Persistent Routes section even after the NIC drops and the
        // active table loses it; scanning past the section header would
        // report that non-active route as Healthy. Stop at the first
        // line of the Persistent Routes section (openclaw audit
        // 2026-11-05: full-scan rewrite introduced this leak).
        if is_persistent_routes_header(line) {
            break;
        }
        // Real output interleaves the Interface List, separator rules,
        // section headers and BLANK LINES between the route rows. A line
        // without fields must be skipped, not end the scan — the `?`
        // form returned None for the whole output the moment a blank
        // line appeared (openclaw audit 2026-11-05: probe was always
        // Unhealthy on Windows). Mirrors the platform-side
        // parse_default_gateway in custos-platform/src/windows.rs.
        let mut fields = line.split_whitespace();
        let Some(destination) = fields.next() else {
            continue;
        };
        if destination != "0.0.0.0" {
            continue;
        }
        let Some(mask) = fields.next() else {
            continue;
        };
        if mask != "0.0.0.0" {
            continue;
        }
        let Some(gateway) = fields.next() else {
            continue;
        };
        if gateway != "On-link" {
            return Some(gateway.to_owned());
        }
    }
    None
}

/// True when `line` is the header of the Persistent Routes section in a
/// localized `route print -4` output. `route` localizes this header on
/// non-English Windows (e.g. zh-CN prints the persistent-routes header),
/// and only recognizing the English title let the scan run through the
/// persistent block and report a stale default gateway as Healthy (openclaw
/// 2026-11-05). Matches the trailing colon because `route` always appends
/// one, so a data row carrying the persistent-routes title as a column
/// value cannot be mistaken for the header. Pure, fixture-testable.
pub fn is_persistent_routes_header(line: &str) -> bool {
    let trimmed = line.trim();
    let without_colon = trimmed.strip_suffix(':').unwrap_or(trimmed);
    matches!(
        without_colon.trim(),
        // English (en-US) and the major localized titles. zh-CN prints
        // the first CJK title below (the real `route` string); the other
        // one is kept as a fallback for locales that use that wording.
        "Persistent Routes"
            | "永久路由"
            | "持久路由"
            | "永続ルート"
            | "영구 경로"
            | "Persistente Routen"
            | "Itinéraires persistants"
            | "Rutas persistentes"
            | "Постоянные маршруты"
            | "Route persistenti"
            | "Rotas persistentes"
            | "Permanente routes"
            | "Trasy trwałe"
            | "Kalıcı rotalar"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resource() -> Resource {
        Resource::new("net", "network-interface")
    }

    #[test]
    fn netif_from_config_requires_interface() {
        assert!(from_config(&json!({})).is_err());
        assert!(from_config(&json!({"interface": "eth0"})).is_ok());
    }

    #[test]
    fn gateway_from_config_validates_port() {
        assert!(gateway_from_config(&json!({})).is_ok());
        assert!(gateway_from_config(&json!({"connect_port": 0})).is_err());
        assert!(gateway_from_config(&json!({"connect_port": 70000})).is_err());
        let probe = gateway_from_config(&json!({"connect_port": 80})).unwrap();
        assert_eq!(probe.connect_port, Some(80));
    }

    #[test]
    fn proc_route_parser_fixture() {
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
enp3s0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
enp3s0\t0001A8C0\t00000000\t0001\t0\t0\t100\tFFFFFF00\t0\t0\t0
";
        let (iface, gateway) = parse_proc_route_default_gateway(table).unwrap();
        assert_eq!(iface, "enp3s0");
        assert_eq!(gateway, "192.168.0.1");
        assert!(parse_proc_route_default_gateway("Iface\tDestination\tGateway\n").is_none());
    }

    #[test]
    fn route_print_parser_fixture() {
        // Verbatim shape of a real `route print -4` (Windows Server 2022):
        // Interface List, a BLANK line, section headers, then Active Routes
        // carrying TWO 0.0.0.0/0 rows — the metric-worse On-link row must
        // be skipped in favour of the real gateway, and the blank line and
        // headers must not abort the scan.
        let output = "\
===========================================================================
Interface List
 12...54 52 00 a1 b2 c3 ......Intel(R) Ethernet Connection I219-LM
  1...................Loopback Pseudo-Interface 1
===========================================================================

IPv4 Route Table
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
          0.0.0.0          0.0.0.0         On-link     192.168.1.42    281
          0.0.0.0          0.0.0.0    192.168.1.1      192.168.1.42     25
        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331
===========================================================================
Persistent Routes:
  Network Address          Netmask  Gateway Address   Metric
      0.0.0.0          0.0.0.0    192.168.1.1  Default
===========================================================================
";
        assert_eq!(
            parse_route_print_default_gateway(output).as_deref(),
            Some("192.168.1.1")
        );
        assert!(parse_route_print_default_gateway("").is_none());
        assert!(parse_route_print_default_gateway("nothing here").is_none());
    }

    #[test]
    fn route_print_parser_ignores_persistent_only_default_gateway() {
        // Active Routes carries no 0.0.0.0/0 row (NIC down, live default
        // route gone) but Persistent Routes still remembers the configured
        // gateway. The parser must NOT report that stale route as the
        // active default gateway.
        let output = "\
===========================================================================
Interface List
 12...54 52 00 a1 b2 c3 ......Intel(R) Ethernet Connection I219-LM
===========================================================================

IPv4 Route Table
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331
===========================================================================
Persistent Routes:
  Network Address          Netmask  Gateway Address   Metric
      0.0.0.0          0.0.0.0    192.168.1.1  Default
===========================================================================
";
        assert_eq!(parse_route_print_default_gateway(output), None);
    }

    #[test]
    fn route_print_parser_stops_at_localized_persistent_headers() {
        // openclaw audit 2026-11-05: non-English Windows localizes the
        // section title (zh-CN prints the persistent-routes header), and
        // only matching the English "Persistent Routes" let the scan run
        // through the persistent block and report a stale gateway as Healthy.
        for header in [
            "Persistent Routes:",
            "永久路由:",
            "持久路由:",
            "永続ルート:",
            "영구 경로:",
            "Persistente Routen:",
            "Itinéraires persistants:",
            "Rutas persistentes:",
            "Постоянные маршруты:",
            "Route persistenti:",
            "Rotas persistentes:",
            "Permanente routes:",
            "Trasy trwałe:",
            "Kalıcı rotalar:",
        ] {
            let output = format!(
                "\
Active Routes:
        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331
{header}
      0.0.0.0          0.0.0.0    192.168.1.1  Default
"
            );
            assert_eq!(
                parse_route_print_default_gateway(&output),
                None,
                "localized header must stop the scan: {header}"
            );
        }
        // Active-only output still parses under a localized marker.
        let zh_active = "\
Active Routes:
          0.0.0.0          0.0.0.0    192.168.1.1      192.168.1.42     25
永久路由:
      0.0.0.0          0.0.0.0    192.168.9.9  Default
";
        assert_eq!(
            parse_route_print_default_gateway(zh_active).as_deref(),
            Some("192.168.1.1"),
            "the active gateway is reported, the persistent one skipped"
        );
    }

    #[test]
    fn netsh_interface_state_recognizes_localized_states() {
        // R12: ja/fr/de/ko localize the Admin State and State values; only
        // matching en/zh-CN reported every interface down on those systems.
        let output = "\
有効        接続済み    有線     イーサネット 2
Activé      Connecté    Ethernet  Ethernet 4
사용 안 함   연결 안 됨   유선      이더넷 6
";
        assert_eq!(
            parse_netsh_interface_state(output, "イーサネット 2"),
            Some(true)
        );
        assert_eq!(
            parse_netsh_interface_state(output, "Ethernet 4"),
            Some(true)
        );
        assert_eq!(
            parse_netsh_interface_state(output, "이더넷 6"),
            Some(false),
            "ko disabled form stays disabled"
        );
    }

    #[test]
    fn netsh_interface_state_parser_skips_separatorless_rows() {
        // A row without the two-space column separator (localized header,
        // dashed rule or a malformed line) must be skipped — the old `?`
        // aborted the whole table and reported a live interface as
        // NotFound. Mirrors custos-platform's parse_netsh_interfaces.
        let output = "\
Admin State  State  Type  Interface Name
===========================================================================
some localized row without separator
Enabled       Connected     Ethernet       Ethernet 3
";
        assert_eq!(
            parse_netsh_interface_state(output, "Ethernet 3"),
            Some(true)
        );
        let disabled = "\
Enabled       Connected     Ethernet       Ethernet 3
Disabled      Disconnected  Ethernet       Ethernet 4
";
        assert_eq!(
            parse_netsh_interface_state(disabled, "Ethernet 4"),
            Some(false)
        );
        assert_eq!(parse_netsh_interface_state(disabled, "Ethernet 9"), None);
    }

    #[test]
    fn netif_up_reports_healthy_lo() {
        // loopback is up on any Linux CI host.
        let probe = NetifProbe {
            interface: "lo".into(),
        };
        let report = probe.probe(&resource());
        assert!(
            matches!(
                report.status,
                HealthStatus::Healthy | HealthStatus::Unreachable
            ),
            "{}",
            report.observation
        );
    }

    // The sysfs NotFound mapping is Linux-only; off Linux the honest verdict
    // for a missing interface is Unreachable (unsupported query).
    #[cfg(target_os = "linux")]
    #[test]
    fn netif_missing_is_unhealthy() {
        let probe = NetifProbe {
            interface: "definitely-not-an-interface".into(),
        };
        let report = probe.probe(&resource());
        assert_eq!(report.status, HealthStatus::Unhealthy);
        assert!(
            report.observation.contains("does not exist"),
            "{}",
            report.observation
        );
    }

    #[test]
    fn gateway_probe_on_this_host_is_a_verdict_not_a_panic() {
        let probe = GatewayProbe { connect_port: None };
        let report = probe.probe(&Resource::new("gw", "default-gateway"));
        // Any concrete verdict, never a panic. Unreachable covers platforms
        // where the route query is honestly unsupported (macOS leg).
        assert!(
            matches!(
                report.status,
                HealthStatus::Healthy | HealthStatus::Unhealthy | HealthStatus::Unreachable
            ),
            "{}",
            report.observation
        );
    }
}
