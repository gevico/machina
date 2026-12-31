//! DTS compilation and overlay application.
//!
//! Compilation runs the external `cc -E` and `dtc` tools as a pipe without
//! temporary files. The tools can be overridden with the `MACHINA_CPP` and
//! `MACHINA_DTC` environment variables.

use std::ffi::OsString;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;

use crate::error::DtError;

/// Environment variable overriding the C preprocessor program.
pub const CPP_ENV_VAR: &str = "MACHINA_CPP";
/// Environment variable overriding the device tree compiler program.
pub const DTC_ENV_VAR: &str = "MACHINA_DTC";

/// Inputs for one DTS compilation.
#[derive(Debug, Clone, Copy)]
pub struct DtsInput<'a> {
    /// Main DTS source file.
    pub file: &'a Path,
    /// Additional fragment sources included after the main file.
    pub fragments: &'a [&'a Path],
    /// Extra directories searched for `#include` directives.
    pub include_dirs: &'a [&'a Path],
    /// Preprocessor definitions, e.g. `"FOO"` or `"FOO=1"`.
    pub defines: &'a [&'a str],
}

/// Compiles a DTS source with its fragments into a DTB blob.
///
/// An in-memory wrapper source includes the main file and every fragment,
/// then runs through
/// `cc -E -nostdinc -undef -D__DTS__ -x assembler-with-cpp` and
/// `dtc -I dts -O dtb -@ -o - -`. No temporary files are written.
///
/// # Errors
///
/// Returns [`DtError::Io`] or [`DtError::ToolNotFound`] if a tool cannot be
/// started, [`DtError::ToolFailed`] if a tool exits with a failure, and
/// [`DtError::InvalidDtb`] if the compiler output is not a valid DTB.
pub fn compile(input: &DtsInput<'_>) -> Result<Vec<u8>, DtError> {
    let mut wrapper = String::new();
    let sources =
        std::iter::once(input.file).chain(input.fragments.iter().copied());
    for source in sources {
        let abs = source.canonicalize()?;
        wrapper.push_str("#include \"");
        wrapper.push_str(&format_cpp_include_path(&abs));
        wrapper.push_str("\"\n");
    }

    let (cpp, cpp_env) = resolve_tool(CPP_ENV_VAR, "cc");
    let (dtc, dtc_env) = resolve_tool(DTC_ENV_VAR, "dtc");

    // `-E` stops the C compiler driver after preprocessing, which works
    // with both clang and gcc.
    let mut cpp_args: Vec<OsString> = vec![
        OsString::from("-E"),
        OsString::from("-nostdinc"),
        OsString::from("-undef"),
        OsString::from("-D__DTS__"),
        OsString::from("-x"),
        OsString::from("assembler-with-cpp"),
    ];
    for dir in input.include_dirs {
        cpp_args.push(OsString::from("-I"));
        cpp_args.push(normalize_cpp_dir_arg(dir));
    }
    for define in input.defines {
        cpp_args.push(OsString::from("-D"));
        cpp_args.push(OsString::from(*define));
    }
    cpp_args.push(OsString::from("-"));

    // Native Win32 builds of `dtc` (e.g. MSYS2 UCRT64) open stdout in text
    // mode and corrupt binary DTB output written to `-o -` by translating
    // 0x0a bytes to 0x0d 0x0a. Write to a temporary file via `-o <path>` on
    // Windows so `dtc` opens the output with `fopen(..., "wb")`.
    #[cfg(windows)]
    let out_dir = tempfile::Builder::new().prefix("machina-dt-").tempdir()?;
    #[cfg(windows)]
    let out_path = out_dir.path().join("out.dtb");
    #[cfg(windows)]
    let dtc_out_arg = normalize_cpp_dir_arg(&out_path);
    #[cfg(not(windows))]
    let dtc_out_arg = OsString::from("-");

    let dtc_args: Vec<OsString> = [
        OsString::from("-I"),
        OsString::from("dts"),
        OsString::from("-O"),
        OsString::from("dtb"),
        OsString::from("-@"),
        OsString::from("-o"),
        dtc_out_arg,
        OsString::from("-"),
    ]
    .into_iter()
    .collect();

    let steps = [
        Step {
            program: cpp,
            env_var: cpp_env,
            args: cpp_args,
        },
        Step {
            program: dtc,
            env_var: dtc_env,
            args: dtc_args,
        },
    ];
    let output = run_pipeline(&steps, wrapper.as_bytes())?;
    #[cfg(windows)]
    {
        let _ = output;
        let dtb = std::fs::read(&out_path)?;
        drop(out_dir);
        Ok(dtb)
    }
    #[cfg(not(windows))]
    {
        Ok(output)
    }
}

/// Applies device tree overlays to a base DTB blob.
///
/// Each overlay is a DTB blob compiled from an overlay source (typically with
/// `dtc -@`). Overlays are applied in order.
///
/// # Errors
///
/// Returns [`DtError::InvalidDtb`] for a malformed base or overlay blob and
/// [`DtError::InvalidOverlay`] if an overlay cannot be applied.
pub fn apply_overlays(
    dtb: &[u8],
    overlays: &[&[u8]],
) -> Result<Vec<u8>, DtError> {
    use dtoolkit::fdt::Fdt;
    use dtoolkit::model::overlay::OverlayApplier;

    let fdt = Fdt::new(dtb)?;
    let mut tree = dtoolkit::model::DeviceTree::from_fdt(&fdt);
    for overlay in overlays {
        let overlay_fdt = Fdt::new(overlay)?;
        let mut applier = OverlayApplier::new(&mut tree);
        applier.apply_overlay(&overlay_fdt)?;
    }
    Ok(tree.to_dtb())
}

/// One stage of the compilation pipeline.
struct Step {
    program: String,
    env_var: &'static str,
    args: Vec<OsString>,
}

/// Resolves a tool program from its environment variable override.
fn resolve_tool(
    env_var: &'static str,
    default: &str,
) -> (String, &'static str) {
    match std::env::var(env_var) {
        Ok(program) if !program.is_empty() => (program, env_var),
        _ => (default.to_string(), env_var),
    }
}

/// Formats a canonical path for a C preprocessor `#include "..."` directive.
///
/// On Windows `Path::canonicalize` returns an extended-length UNC path
/// (`\\?\C:\...`) whose prefix and backslashes are rejected by MinGW `cc -E`.
fn format_cpp_include_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

/// Normalizes a `-I` include directory argument for `cc -E`.
fn normalize_cpp_dir_arg(dir: &Path) -> OsString {
    #[cfg(windows)]
    {
        OsString::from(format_cpp_include_path(dir))
    }
    #[cfg(not(windows))]
    {
        dir.as_os_str().to_os_string()
    }
}

/// Runs a pipeline of tools connected by pipes, feeding `input` to the first
/// stage's stdin and returning the last stage's stdout.
///
/// Every stage's stderr is drained on a dedicated thread so large diagnostics
/// cannot deadlock the pipeline. The first failing stage aborts the run.
fn run_pipeline(steps: &[Step], input: &[u8]) -> Result<Vec<u8>, DtError> {
    if steps.is_empty() {
        return Ok(Vec::new());
    }

    let mut children: Vec<Child> = Vec::new();
    let mut stderr_readers: Vec<std::thread::JoinHandle<String>> = Vec::new();
    let mut prev_stdout: Option<ChildStdout> = None;

    for (idx, step) in steps.iter().enumerate() {
        let stdin = if idx == 0 {
            Stdio::piped()
        } else {
            Stdio::from(prev_stdout.take().expect("previous stage stdout"))
        };
        let mut child = Command::new(&step.program)
            .args(&step.args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => DtError::ToolNotFound {
                    tool: step.program.clone(),
                    env_var: step.env_var,
                },
                _ => DtError::Io(err),
            })?;
        let stderr = child.stderr.take().expect("piped stderr");
        stderr_readers.push(std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut stderr = stderr;
            let _ = stderr.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        }));
        if idx + 1 < steps.len() {
            prev_stdout = child.stdout.take();
        }
        children.push(child);
    }

    // Feed the wrapper source from a helper thread so a large input cannot
    // deadlock the pipeline.
    let mut first_stdin = children[0].stdin.take().expect("piped first stdin");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = first_stdin.write_all(&input);
        // Dropping the stdin handle closes the pipe.
    });

    let mut last_stdout = children
        .last_mut()
        .expect("non-empty steps")
        .stdout
        .take()
        .expect("piped final stdout");
    let mut output = Vec::new();
    last_stdout.read_to_end(&mut output)?;

    writer.join().map_err(|_| {
        DtError::Io(std::io::Error::other("stdin writer thread"))
    })?;

    let stderr_texts: Vec<String> = stderr_readers
        .into_iter()
        .map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| String::from("stderr reader failed"))
        })
        .collect();

    for (idx, mut child) in children.into_iter().enumerate() {
        let status = child.wait()?;
        if !status.success() {
            return Err(DtError::ToolFailed {
                tool: steps[idx].program.clone(),
                status: status.to_string(),
                stderr: stderr_texts[idx].clone(),
            });
        }
    }

    Ok(output)
}
