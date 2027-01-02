// HMP: Human Monitor Protocol (text commands).
//
// Parses text command lines and calls MonitorService
// methods. Formats responses as human readable text.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use machina_memory::fault_inject::{FaultAction, FaultDirection, FaultRule};

use crate::service::MonitorService;

pub const PROMPT: &str = "(machina) ";
const DEFAULT_TRACE_LOG_LIMIT: usize = 64;

/// Handle one HMP command line. Returns the output text
/// (without prompt).
pub fn handle_line(
    line: &str,
    svc: &Arc<Mutex<MonitorService>>,
) -> Option<String> {
    let line = line.trim();
    if line.is_empty() {
        return Some(String::new());
    }

    let parts: Vec<&str> = line.splitn(2, char::is_whitespace).collect();
    let cmd = parts[0];
    let arg = parts.get(1).copied().unwrap_or("").trim();

    match cmd {
        "info" => handle_info(arg, svc),
        "stop" => {
            svc.lock().expect("monitor mutex poisoned").stop();
            Some(String::new())
        }
        "cont" | "c" => {
            svc.lock().expect("monitor mutex poisoned").cont();
            Some(String::new())
        }
        "quit" | "q" => {
            svc.lock().expect("monitor mutex poisoned").quit();
            None // signals exit
        }
        "trace-device" => Some(handle_trace_device(arg, svc)),
        "trace-funcs" => Some(handle_trace_funcs(arg, svc)),
        "trace-log" => Some(handle_trace_log(arg, svc)),
        "inject-fault" => Some(handle_inject_fault(arg, svc)),
        "inject-uart" => Some(handle_inject_uart(arg, svc)),
        "inject-uart-at" => Some(handle_inject_uart_at(arg, svc)),
        "inject-gpio" => Some(handle_inject_gpio(arg, svc)),
        "inject-gpio-at" => Some(handle_inject_gpio_at(arg, svc)),
        "help" | "?" => Some(help_text()),
        _ => Some(format!("unknown command: '{cmd}'\n")),
    }
}

fn handle_info(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> Option<String> {
    let s = svc.lock().expect("monitor mutex poisoned");
    match arg.trim() {
        "memory" => {
            let bytes = s.ram_size();
            if bytes == 0 {
                Some("RAM: not configured\n".into())
            } else {
                let mib = bytes / (1024 * 1024);
                Some(format!("RAM: {mib} MiB ({bytes} bytes)\n"))
            }
        }
        "version" => Some(format!("machina {}\n", env!("CARGO_PKG_VERSION"))),
        "status" => {
            let running = s.query_status();
            if running {
                Some("VM status: running\n".into())
            } else {
                Some("VM status: paused\n".into())
            }
        }
        "vtime" => match (s.query_vtime(), s.query_vtime_ns()) {
            (Some((ticks, insns)), Some(now_ns)) => Some(format!(
                "vtime: ticks={ticks} insns={insns} now_ns={now_ns}\n"
            )),
            _ => Some("vtime: disabled\n".into()),
        },
        "registers" | "regs" => {
            if s.query_status() {
                return Some(
                    "VM must be paused to read \
                     registers\n"
                        .into(),
                );
            }
            match s.take_snapshot() {
                Some(snap) => {
                    let mut out = String::new();
                    for (i, &val) in snap.gpr.iter().enumerate() {
                        let _ = write!(out, " x{i:<2} {val:#018x}");
                        if i % 4 == 3 {
                            out.push('\n');
                        }
                    }
                    let _ = writeln!(out, " pc  {:#018x}", snap.pc);
                    Some(out)
                }
                None => Some("CPU snapshot not available\n".into()),
            }
        }
        "cpus" => {
            let running = s.query_status();
            let cpus = s.query_cpus();
            let mut out = String::new();
            for c in &cpus {
                if running {
                    let _ = writeln!(out, "* CPU #{}: (running)", c.cpu_index);
                } else {
                    let state = if c.halted { "halted" } else { "stopped" };
                    let _ = writeln!(
                        out,
                        "* CPU #{}: pc={:#x} ({state})",
                        c.cpu_index, c.pc
                    );
                }
            }
            Some(out)
        }
        _ => Some(format!("info: unknown subcommand '{arg}'\n")),
    }
}

fn handle_trace_device(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> String {
    let mut tokens = arg.split_whitespace();
    let Some(sub) = tokens.next() else {
        return "usage: trace-device <add <name>|remove <name>|all|clear|list>\n"
            .to_string();
    };
    let s = svc.lock().expect("monitor mutex poisoned");
    match sub {
        "add" => {
            let Some(name) = tokens.next() else {
                return "usage: trace-device add <name>\n".to_string();
            };
            s.trace_device_add(name);
            format!("trace-device: added '{name}'\n")
        }
        "remove" => {
            let Some(name) = tokens.next() else {
                return "usage: trace-device remove <name>\n".to_string();
            };
            s.trace_device_remove(name);
            format!("trace-device: removed '{name}'\n")
        }
        "all" => {
            s.trace_device_all();
            "trace-device: enabled for all devices\n".to_string()
        }
        "clear" => {
            s.trace_device_clear();
            "trace-device: cleared\n".to_string()
        }
        "list" => {
            let list = s.trace_device_list();
            if list.is_empty() {
                "trace-device: none\n".to_string()
            } else {
                format!("{}\n", list.join("\n"))
            }
        }
        _ => format!("trace-device: unknown subcommand '{sub}'\n"),
    }
}

fn handle_trace_funcs(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> String {
    let s = svc.lock().expect("monitor mutex poisoned");
    match arg.trim() {
        "on" => {
            s.trace_funcs_set(true);
            "trace-funcs: on\n".to_string()
        }
        "off" => {
            s.trace_funcs_set(false);
            "trace-funcs: off\n".to_string()
        }
        "status" | "" => {
            let state = if s.trace_funcs_enabled() { "on" } else { "off" };
            format!("trace-funcs: {state}\n")
        }
        other => format!("trace-funcs: unknown subcommand '{other}'\n"),
    }
}

fn handle_trace_log(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> String {
    let limit = if arg.is_empty() {
        DEFAULT_TRACE_LOG_LIMIT
    } else {
        match arg.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                return format!("trace-log: invalid limit '{arg}'\n");
            }
        }
    };
    let events = svc.lock().expect("monitor mutex poisoned").trace_log(limit);
    if events.is_empty() {
        "trace-log: (empty)\n".to_string()
    } else {
        format!("{}\n", events.join("\n"))
    }
}

fn handle_inject_fault(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> String {
    let tokens: Vec<&str> = arg.split_whitespace().collect();
    if tokens.is_empty() {
        return "usage: inject-fault <device> <offset|*> <read|write|both> \
                <force:<hex>|xor:<hex>|drop> [skip=<n>] [count=<n>] | \
                clear | list | remove <id>\n"
            .to_string();
    }
    let s = svc.lock().expect("monitor mutex poisoned");
    match tokens[0] {
        "clear" => match s.clear_faults() {
            Ok(()) => "inject-fault: cleared\n".to_string(),
            Err(e) => format!("inject-fault: error: {e}\n"),
        },
        "list" => match s.list_faults() {
            Ok(rules) if rules.is_empty() => {
                "inject-fault: no rules\n".to_string()
            }
            Ok(rules) => {
                let mut out = String::new();
                for r in rules {
                    let _ = writeln!(out, "{}", format_fault_rule(&r));
                }
                out
            }
            Err(e) => format!("inject-fault: error: {e}\n"),
        },
        "remove" => {
            let Some(id_str) = tokens.get(1) else {
                return "usage: inject-fault remove <id>\n".to_string();
            };
            let Ok(id) = id_str.parse::<u64>() else {
                return format!("inject-fault: invalid id '{id_str}'\n");
            };
            match s.remove_fault(id) {
                Ok(true) => format!("inject-fault: removed rule #{id}\n"),
                Ok(false) => format!("inject-fault: rule #{id} not found\n"),
                Err(e) => format!("inject-fault: error: {e}\n"),
            }
        }
        _ => {
            let rules = match parse_fault_rules(&tokens) {
                Ok(rules) => rules,
                Err(e) => return format!("inject-fault: {e}\n"),
            };
            let mut ids = Vec::with_capacity(rules.len());
            for rule in rules {
                match s.inject_fault(rule) {
                    Ok(id) => ids.push(id),
                    Err(e) => return format!("inject-fault: error: {e}\n"),
                }
            }
            let id_list: Vec<String> =
                ids.iter().map(|id| format!("#{id}")).collect();
            format!("inject-fault: added rule {}\n", id_list.join(", "))
        }
    }
}

fn handle_inject_uart(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> String {
    let Some((idx_str, rest)) = split_first_token(arg) else {
        return "usage: inject-uart <serial_idx> <text>\n".to_string();
    };
    let Ok(serial_idx) = idx_str.parse::<usize>() else {
        return format!("inject-uart: invalid serial index '{idx_str}'\n");
    };
    if rest.is_empty() {
        return "usage: inject-uart <serial_idx> <text>\n".to_string();
    }
    let bytes = unescape_text(rest);
    let len = bytes.len();
    match svc
        .lock()
        .expect("monitor mutex poisoned")
        .inject_uart(serial_idx, &bytes)
    {
        Ok(()) => {
            format!("inject-uart: sent {len} bytes to serial{serial_idx}\n")
        }
        Err(e) => format!("inject-uart: error: {e}\n"),
    }
}

fn handle_inject_uart_at(
    arg: &str,
    svc: &Arc<Mutex<MonitorService>>,
) -> String {
    let Some((tick_str, rest)) = split_first_token(arg) else {
        return "usage: inject-uart-at <tick> <serial_idx> <text>\n"
            .to_string();
    };
    let Some((idx_str, text)) = split_first_token(rest) else {
        return "usage: inject-uart-at <tick> <serial_idx> <text>\n"
            .to_string();
    };
    let Ok(tick) = parse_u64_auto(tick_str) else {
        return format!("inject-uart-at: invalid tick '{tick_str}'\n");
    };
    let Ok(serial_idx) = idx_str.parse::<usize>() else {
        return format!("inject-uart-at: invalid serial index '{idx_str}'\n");
    };
    if text.is_empty() {
        return "usage: inject-uart-at <tick> <serial_idx> <text>\n"
            .to_string();
    }
    let bytes = unescape_text(text);
    match svc
        .lock()
        .expect("monitor mutex poisoned")
        .inject_uart_at(tick, serial_idx, bytes)
    {
        Ok(id) => format!(
            "inject-uart-at: scheduled event #{id} at tick {tick} \
             on serial{serial_idx}\n"
        ),
        Err(e) => format!("inject-uart-at: error: {e}\n"),
    }
}

fn handle_inject_gpio(arg: &str, svc: &Arc<Mutex<MonitorService>>) -> String {
    let tokens: Vec<&str> = arg.split_whitespace().collect();
    if tokens.len() != 3 {
        return "usage: inject-gpio <device> <pin> <0|1>\n".to_string();
    }
    let device = tokens[0];
    let Ok(pin) = tokens[1].parse::<u32>() else {
        return format!("inject-gpio: invalid pin '{}'\n", tokens[1]);
    };
    let Ok(level) = parse_gpio_level(tokens[2]) else {
        return format!("inject-gpio: invalid level '{}'\n", tokens[2]);
    };
    match svc
        .lock()
        .expect("monitor mutex poisoned")
        .inject_gpio(device, pin, level)
    {
        Ok(()) => format!(
            "inject-gpio: set {device} pin {pin} = {}\n",
            u8::from(level)
        ),
        Err(e) => format!("inject-gpio: error: {e}\n"),
    }
}

fn handle_inject_gpio_at(
    arg: &str,
    svc: &Arc<Mutex<MonitorService>>,
) -> String {
    let tokens: Vec<&str> = arg.split_whitespace().collect();
    if tokens.len() != 4 {
        return "usage: inject-gpio-at <tick> <device> <pin> <0|1>\n"
            .to_string();
    }
    let Ok(tick) = parse_u64_auto(tokens[0]) else {
        return format!("inject-gpio-at: invalid tick '{}'\n", tokens[0]);
    };
    let device = tokens[1].to_string();
    let Ok(pin) = tokens[2].parse::<u32>() else {
        return format!("inject-gpio-at: invalid pin '{}'\n", tokens[2]);
    };
    let Ok(level) = parse_gpio_level(tokens[3]) else {
        return format!("inject-gpio-at: invalid level '{}'\n", tokens[3]);
    };
    match svc.lock().expect("monitor mutex poisoned").inject_gpio_at(
        tick,
        device.clone(),
        pin,
        level,
    ) {
        Ok(id) => format!(
            "inject-gpio-at: scheduled event #{id} at tick {tick} \
             ({device} pin {pin} = {})\n",
            u8::from(level)
        ),
        Err(e) => format!("inject-gpio-at: error: {e}\n"),
    }
}

fn split_first_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => {
            let head = &trimmed[..idx];
            let rest = trimmed[idx..].trim_start();
            Some((head, rest))
        }
        None => Some((trimmed, "")),
    }
}

fn parse_u64_auto(s: &str) -> Result<u64, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid hex value '{s}'"))
    } else {
        s.parse::<u64>()
            .map_err(|_| format!("invalid integer '{s}'"))
    }
}

fn parse_hex_u64(s: &str) -> Result<u64, String> {
    let raw = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u64::from_str_radix(raw, 16).map_err(|_| format!("invalid hex value '{s}'"))
}

fn parse_gpio_level(s: &str) -> Result<bool, String> {
    match s {
        "0" | "low" | "false" => Ok(false),
        "1" | "high" | "true" => Ok(true),
        _ => Err(format!("expected 0 or 1, got '{s}'")),
    }
}

fn unescape_text(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push(b'\n'),
                Some('r') => out.push(b'\r'),
                Some('t') => out.push(b'\t'),
                Some('\\') => out.push(b'\\'),
                Some(other) => {
                    out.push(b'\\');
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(
                        other.encode_utf8(&mut buf).as_bytes(),
                    );
                }
                None => out.push(b'\\'),
            }
        } else {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

pub(crate) fn parse_fault_offset(
    spec: &str,
) -> Result<(Option<u64>, Option<u64>), String> {
    if spec == "*" {
        return Ok((None, None));
    }
    if let Some((start, end)) = spec.split_once("..") {
        let s = parse_u64_auto(start)?;
        let e = parse_u64_auto(end)?;
        if e < s {
            return Err(format!("offset range end {e:#x} < start {s:#x}"));
        }
        return Ok((Some(s), Some(e)));
    }
    Ok((Some(parse_u64_auto(spec)?), None))
}

pub(crate) fn parse_fault_direction(
    spec: &str,
) -> Result<FaultDirection, String> {
    match spec {
        "read" | "r" => Ok(FaultDirection::Read),
        "write" | "w" => Ok(FaultDirection::Write),
        "both" | "rw" => Ok(FaultDirection::Both),
        _ => Err(format!(
            "invalid direction '{spec}' (expected read, write, or both)"
        )),
    }
}

pub(crate) fn build_fault_rules(
    device: String,
    offset: Option<u64>,
    offset_end: Option<u64>,
    direction: FaultDirection,
    action_spec: &str,
    skip_hits: u64,
    max_triggers: Option<u64>,
) -> Result<Vec<FaultRule>, String> {
    if let (Some(start), Some(end)) = (offset, offset_end) {
        if end < start {
            return Err(format!(
                "offset range end {end:#x} < start {start:#x}"
            ));
        }
    }
    let make = |dir, action| FaultRule {
        id: 0,
        device: device.clone(),
        offset,
        offset_end,
        direction: dir,
        action,
        skip_hits,
        max_triggers,
    };
    if let Some(hex) = action_spec.strip_prefix("force:") {
        if direction == FaultDirection::Write {
            return Err("force action requires read or both direction".into());
        }
        let val = parse_hex_u64(hex)?;
        Ok(vec![make(
            FaultDirection::Read,
            FaultAction::ForceRead(val),
        )])
    } else if let Some(hex) = action_spec.strip_prefix("xor:") {
        let mask = parse_hex_u64(hex)?;
        match direction {
            FaultDirection::Read => {
                Ok(vec![make(FaultDirection::Read, FaultAction::XorRead(mask))])
            }
            FaultDirection::Write => Ok(vec![make(
                FaultDirection::Write,
                FaultAction::XorWrite(mask),
            )]),
            FaultDirection::Both => Ok(vec![
                make(FaultDirection::Read, FaultAction::XorRead(mask)),
                make(FaultDirection::Write, FaultAction::XorWrite(mask)),
            ]),
        }
    } else if action_spec == "drop" {
        if direction == FaultDirection::Read {
            return Err("drop action requires write or both direction".into());
        }
        Ok(vec![make(FaultDirection::Write, FaultAction::DropWrite)])
    } else {
        Err(format!(
            "invalid action '{action_spec}' \
             (expected force:<hex>, xor:<hex>, or drop)"
        ))
    }
}

fn parse_fault_rules(tokens: &[&str]) -> Result<Vec<FaultRule>, String> {
    if tokens.len() < 4 {
        return Err("expected <device> <offset|*> <read|write|both> \
             <force:<hex>|xor:<hex>|drop> [skip=<n>] [count=<n>]"
            .to_string());
    }
    let device = tokens[0].to_string();
    let (offset, offset_end) = parse_fault_offset(tokens[1])?;
    let direction = parse_fault_direction(tokens[2])?;
    let action_spec = tokens[3];
    let mut skip_hits = 0u64;
    let mut max_triggers = None;
    for extra in &tokens[4..] {
        if let Some(v) = extra.strip_prefix("skip=") {
            skip_hits = parse_u64_auto(v)?;
        } else if let Some(v) = extra.strip_prefix("count=") {
            max_triggers = Some(parse_u64_auto(v)?);
        } else {
            return Err(format!("unknown option '{extra}'"));
        }
    }
    build_fault_rules(
        device,
        offset,
        offset_end,
        direction,
        action_spec,
        skip_hits,
        max_triggers,
    )
}

fn format_fault_rule(r: &FaultRule) -> String {
    let off = match (r.offset, r.offset_end) {
        (None, None) => "*".to_string(),
        (Some(s), None) => format!("{s:#x}"),
        (Some(s), Some(e)) => format!("{s:#x}..{e:#x}"),
        (None, Some(e)) => format!("0..{e:#x}"),
    };
    let dir = match r.direction {
        FaultDirection::Read => "read",
        FaultDirection::Write => "write",
        FaultDirection::Both => "both",
    };
    let act = match r.action {
        FaultAction::ForceRead(v) => format!("force:{v:#x}"),
        FaultAction::XorRead(m) | FaultAction::XorWrite(m) => {
            format!("xor:{m:#x}")
        }
        FaultAction::DropWrite => "drop".to_string(),
    };
    let count = r
        .max_triggers
        .map_or_else(|| "inf".to_string(), |c| c.to_string());
    format!(
        "#{id} dev={dev} off={off} dir={dir} action={act} \
         skip={skip} count={count}",
        id = r.id,
        dev = r.device,
        skip = r.skip_hits,
    )
}

fn help_text() -> String {
    "\
info version    -- show machina version\n\
info status     -- VM run state\n\
info registers  -- dump GPRs (paused only)\n\
info cpus       -- list vCPUs\n\
info memory     -- show guest RAM size\n\
info vtime      -- show virtual clock ticks and instructions\n\
stop            -- pause vCPU\n\
cont (c)        -- resume vCPU\n\
quit (q)        -- exit emulator\n\
trace-device <add <name>|remove <name>|all|clear|list>\n\
trace-funcs <on|off|status>\n\
trace-log [limit]\n\
inject-fault <dev> <off|*> <read|write|both> <force:<hex>|xor:<hex>|drop> \
[skip=<n>] [count=<n>]\n\
inject-fault <clear|list|remove <id>>\n\
inject-uart <serial_idx> <text>\n\
inject-uart-at <tick> <serial_idx> <text>\n\
inject-gpio <device> <pin> <0|1>\n\
inject-gpio-at <tick> <device> <pin> <0|1>\n\
help (?)        -- this message\n"
        .to_string()
}

/// Run an interactive HMP session on the given reader
/// and writer. Blocks until quit or EOF.
pub fn run_interactive<R, W>(
    reader: &mut R,
    writer: &mut W,
    svc: Arc<Mutex<MonitorService>>,
) where
    R: std::io::BufRead,
    W: std::io::Write,
{
    let _ = write!(writer, "{PROMPT}");
    let _ = writer.flush();

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        match handle_line(&line, &svc) {
            Some(output) => {
                let _ = write!(writer, "{output}");
                let _ = write!(writer, "{PROMPT}");
                let _ = writer.flush();
            }
            None => break, // quit
        }
    }
}
