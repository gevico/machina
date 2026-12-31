//! Tests for serial backend selection from the devicetree aliases.

#[cfg(unix)]
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::time::Duration;

use machina_dt::compile;
use machina_dt::DeviceTree;
use machina_dt::DtsInput;
use machina_hw_core::chardev::ChardevResolver;
use machina_platform::parse_serial_specs;
use machina_platform::resolve_serials;
use machina_platform::PlatformError;
use machina_platform::SerialSpec;

const SERIAL_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/serial/serial.dts"
);
const DANGLING_DTS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/platform/serial/dangling.dts"
);

const UART0: &str = "/soc/serial@10000000";
const UART1: &str = "/soc/serial@10001000";

fn tree(file: &str) -> DeviceTree {
    let input = DtsInput {
        file: Path::new(file),
        fragments: &[],
        include_dirs: &[],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn board_tree() -> DeviceTree {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../catalog");
    let board = Path::new(root).join("boards/machina/riscv64-ref");
    let dts_dir = Path::new(root).join("socs");
    let include = Path::new(root).join("include");
    let input = DtsInput {
        file: &board.join("riscv64-ref.dts"),
        fragments: &[],
        include_dirs: &[dts_dir.as_path(), include.as_path()],
        defines: &[],
    };
    let dtb = compile(&input).expect("compile board dts");
    DeviceTree::from_dtb(&dtb).expect("parse compiled tree")
}

fn specs(list: &[&str]) -> Vec<SerialSpec> {
    parse_serial_specs(list).expect("valid specs")
}

#[test]
fn parses_every_spec_form() {
    assert_eq!("stdio".parse::<SerialSpec>().unwrap(), SerialSpec::Stdio);
    assert_eq!("null".parse::<SerialSpec>().unwrap(), SerialSpec::Null);
    assert_eq!(
        "file:/out/uart.log".parse::<SerialSpec>().unwrap(),
        SerialSpec::File(PathBuf::from("/out/uart.log"))
    );
    assert_eq!(
        "pipe:/run/uart".parse::<SerialSpec>().unwrap(),
        SerialSpec::Pipe(PathBuf::from("/run/uart"))
    );
}

#[test]
fn rejects_unknown_and_empty_specs() {
    for bad in ["tcp:1234", "file:", "pipe:", "", "stdio:x"] {
        let err = bad.parse::<SerialSpec>().unwrap_err();
        assert!(
            matches!(&err, PlatformError::InvalidSerialSpec { spec, .. }
                if spec == bad),
            "{bad}: {err}"
        );
        assert!(err.to_string().contains(&format!("'{bad}'")), "{err}");
    }
}

#[test]
fn specs_map_onto_aliases_in_order() {
    let t = tree(SERIAL_DTS);
    let s = specs(&["file:/a.log", "null"]);
    let plan = resolve_serials(&t, &s, false).expect("resolve");
    assert_eq!(
        plan.assignments(),
        &[
            (UART0.to_string(), SerialSpec::File("/a.log".into())),
            (UART1.to_string(), SerialSpec::Null),
        ]
    );
}

#[test]
fn board_source_serial_alias_reaches_its_uart() {
    let t = board_tree();
    let plan = resolve_serials(&t, &specs(&["null"]), false).expect("resolve");
    assert_eq!(
        plan.assignments(),
        &[("/soc/serial@10000000".to_string(), SerialSpec::Null)]
    );
}

#[test]
fn single_spec_leaves_later_aliases_null() {
    let t = tree(SERIAL_DTS);
    let plan = resolve_serials(&t, &specs(&["stdio"]), true).expect("resolve");
    assert_eq!(plan.backend(UART0), Some(&SerialSpec::Stdio));
    assert_eq!(plan.backend(UART1), Some(&SerialSpec::Null));
}

#[test]
fn default_puts_stdio_on_stdout_path_under_nographic() {
    let t = tree(SERIAL_DTS);
    let plan = resolve_serials(&t, &[], true).expect("resolve");
    assert_eq!(plan.backend(UART0), Some(&SerialSpec::Null));
    assert_eq!(plan.backend(UART1), Some(&SerialSpec::Stdio));
}

#[test]
fn default_without_nographic_is_null_everywhere() {
    let t = tree(SERIAL_DTS);
    let plan = resolve_serials(&t, &[], false).expect("resolve");
    assert_eq!(plan.assignments().len(), 2);
    for (path, spec) in plan.assignments() {
        assert_eq!(spec, &SerialSpec::Null, "{path}");
    }
}

#[test]
fn too_many_specs_is_an_error() {
    let t = tree(SERIAL_DTS);
    let s = specs(&["null", "null", "stdio"]);
    let err = resolve_serials(&t, &s, false).unwrap_err();
    assert!(
        matches!(
            err,
            PlatformError::TooManySerials {
                specs: 3,
                aliases: 2
            }
        ),
        "{err}"
    );
}

#[test]
fn dangling_alias_names_the_alias_and_path() {
    let t = tree(DANGLING_DTS);
    let err = resolve_serials(&t, &[], false).unwrap_err();
    assert!(
        matches!(&err, PlatformError::SerialAliasDangling { alias, path }
            if alias == "serial0" && path == "/soc/serial@20000000"),
        "{err}"
    );
}

#[test]
fn file_backend_receives_written_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("uart0.log");
    let spec = format!("file:{}", log.display());
    let t = tree(SERIAL_DTS);
    let plan = resolve_serials(&t, &specs(&[&spec]), false).expect("resolve");

    // The device looks its chardev up through `/machine/chardev/<name>`.
    let mut fe = plan
        .take_frontend("/machine/chardev/serial@10000000")
        .expect("take frontend");
    fe.write(b"hello serial\n");
    assert!(
        plan.take_frontend(UART0).is_err(),
        "frontend is already taken"
    );
    plan.put_frontend(UART0, fe).expect("put frontend back");
    drop(plan);

    assert_eq!(std::fs::read(&log).expect("read log"), b"hello serial\n");
}

#[cfg(unix)]
#[test]
fn pipe_backend_delivers_bytes_through_a_fifo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("uart1.fifo");
    match Command::new("mkfifo").arg(&path).status() {
        Ok(status) => assert!(status.success(), "mkfifo failed: {status}"),
        Err(e) => {
            eprintln!("SKIP: mkfifo is not available: {e}");
            return;
        }
    }

    // Opening a FIFO for reading blocks until a writer exists, so the
    // reader runs on its own thread and the backend open releases it.
    let (tx, rx) = mpsc::channel();
    let fifo = path.clone();
    let reader = std::thread::spawn(move || {
        let mut input = std::fs::File::open(&fifo).expect("open fifo");
        let mut buf = [0u8; 4];
        input.read_exact(&mut buf).expect("read fifo");
        tx.send(buf).expect("send bytes");
    });

    let spec = format!("pipe:{}", path.display());
    let t = tree(SERIAL_DTS);
    let plan =
        resolve_serials(&t, &specs(&["null", &spec]), false).expect("resolve");
    let mut fe = plan.take_frontend(UART1).expect("take frontend");
    fe.write(b"ping");

    let got = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("reader received bytes");
    assert_eq!(&got, b"ping");
    reader.join().expect("reader thread");
}

#[test]
fn pipe_backend_accepts_a_regular_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("uart1.pipe");
    std::fs::write(&path, b"").expect("create file");
    let spec = format!("pipe:{}", path.display());
    let t = tree(SERIAL_DTS);
    let plan =
        resolve_serials(&t, &specs(&["null", &spec]), false).expect("resolve");
    let mut fe = plan.take_frontend(UART1).expect("take frontend");
    fe.write(b"ping");
    assert_eq!(std::fs::read(&path).expect("read pipe"), b"ping");
}

#[test]
fn unknown_chardev_path_is_rejected() {
    let t = tree(SERIAL_DTS);
    let plan = resolve_serials(&t, &[], false).expect("resolve");
    assert!(plan.take_frontend("/soc/serial@dead").is_err());
}
