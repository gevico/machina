// MMP: Machina Monitor Protocol (restricted QMP subset).
//
// JSON wire protocol compatible with QMP format:
// Greeting on connect, {"execute":"cmd","arguments":{}} requests,
// and {"return":{}} or {"error":{}} responses.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use machina_memory::fault_inject::{FaultAction, FaultDirection, FaultRule};
use serde_json::{json, Value};

use crate::hmp::{
    build_fault_rules, parse_fault_direction, parse_fault_offset,
};
use crate::service::MonitorService;

const DEFAULT_TRACE_LOG_LIMIT: usize = 64;

/// Decode `CARGO_PKG_VERSION` into a (major, minor, micro) triple
/// for the QMP compatible `query-version` response. Non numeric or
/// missing components default to 0.
fn parse_pkg_version() -> (u64, u64, u64) {
    let mut parts = env!("CARGO_PKG_VERSION").split('.');
    let parse = |s: Option<&str>| -> u64 {
        s.and_then(|p| p.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    (
        parse(parts.next()),
        parse(parts.next()),
        parse(parts.next()),
    )
}

/// Build the QMP greeting line. The advertised `version` triple is
/// derived from the same `CARGO_PKG_VERSION` source as
/// `query-version`, so a single session never reports two
/// different versions to a client.
#[must_use]
pub fn greeting() -> String {
    let (major, minor, micro) = parse_pkg_version();
    json!({
        "QMP": {
            "version": {
                "machina": {
                    "major": major,
                    "minor": minor,
                    "micro": micro,
                }
            },
            "capabilities": [],
        }
    })
    .to_string()
}

/// Run MMP server on a TCP listener. Blocks until
/// quit is requested.
pub fn run_tcp(listener: TcpListener, svc: Arc<Mutex<MonitorService>>) {
    listener.set_nonblocking(false).expect("set_nonblocking");
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                if handle_connection(s, &svc) {
                    break; // quit requested
                }
            }
            Err(_) => {
                if svc
                    .lock()
                    .expect("monitor mutex poisoned")
                    .state
                    .is_quit_requested()
                {
                    break;
                }
            }
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    svc: &Arc<Mutex<MonitorService>>,
) -> bool {
    // Send greeting.
    let _ = writeln!(stream, "{}", greeting());
    let _ = stream.flush();

    let reader =
        BufReader::new(stream.try_clone().expect("failed to clone TCP stream"));
    let mut caps_done = false;

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = generic_error(format!("JSON parse error: {e}"));
                let _ = writeln!(stream, "{err}");
                let _ = stream.flush();
                continue;
            }
        };

        let cmd = req["execute"].as_str().unwrap_or("").to_string();

        if !caps_done && cmd != "qmp_capabilities" {
            let err = json!({
                "error": {
                    "class": "CommandNotFound",
                    "desc":
                        "qmp_capabilities required first"
                }
            });
            let _ = writeln!(stream, "{err}");
            let _ = stream.flush();
            continue;
        }

        let args = req.get("arguments").unwrap_or(&Value::Null);
        let resp = dispatch_with_args(&cmd, args, svc);
        let _ = writeln!(stream, "{resp}");
        let _ = stream.flush();

        if cmd == "qmp_capabilities" {
            caps_done = true;
        }
        // Both quit and its QMP alias system_powerdown must end the
        // connection loop. Without this the dispatch arm flips
        // quit_requested but reader.lines() keeps blocking, so a
        // peer that holds the socket open after system_powerdown
        // leaves the monitor thread parked indefinitely.
        if cmd == "quit" || cmd == "system_powerdown" {
            return true;
        }
    }
    false
}

/// Dispatch a command without arguments and return the JSON response.
pub fn dispatch(cmd: &str, svc: &Arc<Mutex<MonitorService>>) -> Value {
    dispatch_with_args(cmd, &Value::Null, svc)
}

/// Dispatch a command with optional JSON arguments and return the JSON
/// response.
pub fn dispatch_with_args(
    cmd: &str,
    args: &Value,
    svc: &Arc<Mutex<MonitorService>>,
) -> Value {
    let s = svc.lock().expect("monitor mutex poisoned");
    match cmd {
        "qmp_capabilities" => json!({"return": {}}),
        "query-version" => {
            // QMP `VersionInfo` shape: the `qemu` key carries the
            // version triple (major/minor/micro) and `package`
            // carries the project name. Keeping the key name
            // `qemu` rather than `machina` lets standard QMP
            // tooling deserialise this response; the greeting
            // mirrors the same triple under `machina`.
            let (major, minor, micro) = parse_pkg_version();
            json!({
                "return": {
                    "qemu": {
                        "major": major,
                        "minor": minor,
                        "micro": micro,
                    },
                    "package": "machina",
                }
            })
        }
        "query-status" => {
            let running = s.query_status();
            json!({"return": {"running": running}})
        }
        "query-vtime" => match (s.query_vtime(), s.query_vtime_ns()) {
            (Some((ticks, insns)), Some(now_ns)) => json!({
                "return": {
                    "enabled": true,
                    "ticks": ticks,
                    "insns": insns,
                    "now_ns": now_ns,
                }
            }),
            _ => json!({"return": {"enabled": false}}),
        },
        "stop" => {
            drop(s);
            svc.lock().expect("monitor mutex poisoned").stop();
            json!({"return": {}})
        }
        "cont" => {
            s.cont();
            json!({"return": {}})
        }
        "quit" | "system_powerdown" => {
            s.quit();
            json!({"return": {}})
        }
        "query-cpus-fast" => {
            let cpus = s.query_cpus();
            let arr: Vec<Value> = cpus
                .iter()
                .map(|c| {
                    json!({
                        "cpu-index": c.cpu_index,
                        "qom-path": format!(
                            "/machine/cpu[{}]",
                            c.cpu_index
                        ),
                        "thread-id": 0,
                        "halted": c.halted,
                        "arch": c.arch,
                        "props": {
                            "core-id": c.cpu_index
                        },
                        "target": c.arch,
                    })
                })
                .collect();
            json!({"return": arr})
        }
        "trace-device" => dispatch_trace_device(&s, args),
        "trace-funcs" => dispatch_trace_funcs(&s, args),
        "trace-log" => dispatch_trace_log(&s, args),
        "inject-fault" => dispatch_inject_fault(&s, args),
        "inject-uart" => dispatch_inject_uart(&s, args),
        "inject-uart-at" => dispatch_inject_uart_at(&s, args),
        "inject-gpio" => dispatch_inject_gpio(&s, args),
        "inject-gpio-at" => dispatch_inject_gpio_at(&s, args),
        "system_reset" => generic_error("system_reset not implemented"),
        _ => {
            json!({
                "error": {
                    "class": "CommandNotFound",
                    "desc": format!("command '{cmd}' not found")
                }
            })
        }
    }
}

fn generic_error(desc: impl Into<String>) -> Value {
    json!({
        "error": {
            "class": "GenericError",
            "desc": desc.into(),
        }
    })
}

fn dispatch_trace_device(s: &MonitorService, args: &Value) -> Value {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    match action {
        "add" => {
            let Some(name) = args.get("name").and_then(Value::as_str) else {
                return generic_error("trace-device add requires 'name'");
            };
            s.trace_device_add(name);
            json!({"return": {}})
        }
        "remove" => {
            let Some(name) = args.get("name").and_then(Value::as_str) else {
                return generic_error("trace-device remove requires 'name'");
            };
            s.trace_device_remove(name);
            json!({"return": {}})
        }
        "all" => {
            s.trace_device_all();
            json!({"return": {}})
        }
        "clear" => {
            s.trace_device_clear();
            json!({"return": {}})
        }
        "list" => json!({"return": {"devices": s.trace_device_list()}}),
        other => {
            generic_error(format!("trace-device: unknown action '{other}'"))
        }
    }
}

fn dispatch_trace_funcs(s: &MonitorService, args: &Value) -> Value {
    if let Some(enabled) = args.get("enabled").and_then(Value::as_bool) {
        s.trace_funcs_set(enabled);
        return json!({"return": {"enabled": s.trace_funcs_enabled()}});
    }
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
        "on" => {
            s.trace_funcs_set(true);
            json!({"return": {"enabled": true}})
        }
        "off" => {
            s.trace_funcs_set(false);
            json!({"return": {"enabled": false}})
        }
        "status" => json!({"return": {"enabled": s.trace_funcs_enabled()}}),
        other => {
            generic_error(format!("trace-funcs: unknown action '{other}'"))
        }
    }
}

fn dispatch_trace_log(s: &MonitorService, args: &Value) -> Value {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_TRACE_LOG_LIMIT, |n| {
            usize::try_from(n).unwrap_or(usize::MAX)
        });
    json!({"return": {"events": s.trace_log(limit)}})
}

fn dispatch_inject_fault(s: &MonitorService, args: &Value) -> Value {
    if let Some(op) = args
        .get("op")
        .or_else(|| args.get("action"))
        .and_then(Value::as_str)
    {
        match op {
            "clear" => {
                return match s.clear_faults() {
                    Ok(()) => json!({"return": {}}),
                    Err(e) => generic_error(e),
                };
            }
            "list" => {
                return match s.list_faults() {
                    Ok(rules) => {
                        let list: Vec<Value> =
                            rules.iter().map(fault_rule_to_json).collect();
                        json!({"return": {"rules": list}})
                    }
                    Err(e) => generic_error(e),
                };
            }
            "remove" => {
                let Some(id) = args.get("id").and_then(Value::as_u64) else {
                    return generic_error("inject-fault remove requires 'id'");
                };
                return match s.remove_fault(id) {
                    Ok(removed) => json!({"return": {"removed": removed}}),
                    Err(e) => generic_error(e),
                };
            }
            _ => {}
        }
    }

    let Some(device) = args.get("device").and_then(Value::as_str) else {
        return generic_error("inject-fault requires 'device'");
    };
    let (offset, mut offset_end) = match args.get("offset") {
        None | Some(Value::Null) => (None, None),
        Some(Value::Number(n)) => {
            let Some(v) = n.as_u64() else {
                return generic_error(
                    "inject-fault: 'offset' must be a non negative integer",
                );
            };
            (Some(v), None)
        }
        Some(Value::String(spec)) => match parse_fault_offset(spec) {
            Ok(pair) => pair,
            Err(e) => return generic_error(e),
        },
        _ => return generic_error("inject-fault: invalid 'offset'"),
    };
    match args.get("offset_end") {
        None | Some(Value::Null) => {}
        Some(Value::Number(n)) => {
            let Some(end) = n.as_u64() else {
                return generic_error(
                    "inject-fault: 'offset_end' must be a non negative integer",
                );
            };
            offset_end = Some(end);
        }
        Some(Value::String(spec)) => match parse_fault_offset(spec) {
            Ok((Some(end), None)) => offset_end = Some(end),
            Ok(_) => {
                return generic_error("inject-fault: invalid 'offset_end'");
            }
            Err(e) => return generic_error(e),
        },
        _ => return generic_error("inject-fault: invalid 'offset_end'"),
    }
    if let (Some(start), Some(end)) = (offset, offset_end) {
        if end < start {
            return generic_error(format!(
                "inject-fault: offset_end {end:#x} < offset {start:#x}"
            ));
        }
    }
    let dir_str = args
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("read");
    let direction = match parse_fault_direction(dir_str) {
        Ok(d) => d,
        Err(e) => return generic_error(e),
    };
    let Some(action_spec) = args
        .get("fault")
        .or_else(|| args.get("action"))
        .and_then(Value::as_str)
    else {
        return generic_error("inject-fault requires 'action'");
    };
    let skip_hits = args.get("skip").and_then(Value::as_u64).unwrap_or(0);
    let max_triggers = args.get("count").and_then(Value::as_u64);
    let rules = match build_fault_rules(
        device.to_string(),
        offset,
        offset_end,
        direction,
        action_spec,
        skip_hits,
        max_triggers,
    ) {
        Ok(rules) => rules,
        Err(e) => return generic_error(e),
    };
    let mut ids = Vec::with_capacity(rules.len());
    for rule in rules {
        match s.inject_fault(rule) {
            Ok(id) => ids.push(id),
            Err(e) => return generic_error(e),
        }
    }
    json!({"return": {"id": ids[0], "ids": ids}})
}

fn fault_rule_to_json(r: &FaultRule) -> Value {
    let dir = match r.direction {
        FaultDirection::Read => "read",
        FaultDirection::Write => "write",
        FaultDirection::Both => "both",
    };
    let action = match r.action {
        FaultAction::ForceRead(v) => format!("force:{v:#x}"),
        FaultAction::XorRead(m) | FaultAction::XorWrite(m) => {
            format!("xor:{m:#x}")
        }
        FaultAction::DropWrite => "drop".to_string(),
    };
    json!({
        "id": r.id,
        "device": r.device,
        "offset": r.offset,
        "offset_end": r.offset_end,
        "direction": dir,
        "action": action,
        "skip": r.skip_hits,
        "count": r.max_triggers,
    })
}

fn extract_uart_bytes(args: &Value) -> Result<Vec<u8>, Value> {
    if let Some(arr) = args.get("bytes").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(n) = item.as_u64().and_then(|v| u8::try_from(v).ok())
            else {
                return Err(generic_error("invalid byte value in 'bytes'"));
            };
            out.push(n);
        }
        return Ok(out);
    }
    if let Some(text) = args.get("text").and_then(Value::as_str) {
        return Ok(text.as_bytes().to_vec());
    }
    Err(generic_error("expected 'text' or 'bytes' argument"))
}

fn extract_serial_idx(args: &Value) -> Result<usize, Value> {
    let raw = args
        .get("serial")
        .or_else(|| args.get("serial_idx"))
        .and_then(Value::as_u64)
        .ok_or_else(|| generic_error("expected 'serial' index"))?;
    usize::try_from(raw).map_err(|_| generic_error("serial index out of range"))
}

fn extract_gpio_level(args: &Value) -> Result<bool, Value> {
    match args.get("level") {
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(generic_error("gpio 'level' must be 0, 1, or boolean")),
        },
        _ => Err(generic_error("expected boolean or 0/1 'level'")),
    }
}

fn dispatch_inject_uart(s: &MonitorService, args: &Value) -> Value {
    let serial = match extract_serial_idx(args) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let bytes = match extract_uart_bytes(args) {
        Ok(b) => b,
        Err(e) => return e,
    };
    match s.inject_uart(serial, &bytes) {
        Ok(()) => json!({"return": {}}),
        Err(e) => generic_error(e),
    }
}

fn dispatch_inject_uart_at(s: &MonitorService, args: &Value) -> Value {
    let Some(tick) = args.get("tick").and_then(Value::as_u64) else {
        return generic_error("inject-uart-at requires 'tick'");
    };
    let serial = match extract_serial_idx(args) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let bytes = match extract_uart_bytes(args) {
        Ok(b) => b,
        Err(e) => return e,
    };
    match s.inject_uart_at(tick, serial, bytes) {
        Ok(id) => json!({"return": {"id": id}}),
        Err(e) => generic_error(e),
    }
}

fn dispatch_inject_gpio(s: &MonitorService, args: &Value) -> Value {
    let Some(device) = args.get("device").and_then(Value::as_str) else {
        return generic_error("inject-gpio requires 'device'");
    };
    let Some(pin) = args
        .get("pin")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    else {
        return generic_error("inject-gpio requires u32 'pin'");
    };
    let level = match extract_gpio_level(args) {
        Ok(l) => l,
        Err(e) => return e,
    };
    match s.inject_gpio(device, pin, level) {
        Ok(()) => json!({"return": {}}),
        Err(e) => generic_error(e),
    }
}

fn dispatch_inject_gpio_at(s: &MonitorService, args: &Value) -> Value {
    let Some(tick) = args.get("tick").and_then(Value::as_u64) else {
        return generic_error("inject-gpio-at requires 'tick'");
    };
    let Some(device) = args.get("device").and_then(Value::as_str) else {
        return generic_error("inject-gpio-at requires 'device'");
    };
    let Some(pin) = args
        .get("pin")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    else {
        return generic_error("inject-gpio-at requires u32 'pin'");
    };
    let level = match extract_gpio_level(args) {
        Ok(l) => l,
        Err(e) => return e,
    };
    match s.inject_gpio_at(tick, device.to_string(), pin, level) {
        Ok(id) => json!({"return": {"id": id}}),
        Err(e) => generic_error(e),
    }
}
