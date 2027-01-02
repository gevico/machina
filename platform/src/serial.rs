//! Serial backend selection for the devicetree-driven platform.
//!
//! `-serial <spec>` maps in order onto `/aliases/serial0`, `serial1`, and
//! so on. Without `-serial`, the node `/chosen/stdout-path` points at gets
//! stdio under `-nographic` and every other serial node gets null.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use machina_dt::DeviceTree;
use machina_dt::NodeId;
use machina_hw_core::chardev::{
    ByteCb, CharFrontend, Chardev, ChardevResolveError, ChardevResolver,
    FileChardev, NullChardev, PipeChardev, StdioChardev,
};

use crate::error::PlatformError;

/// Prefix of the chardev object path the devicetree drivers link to.
const CHARDEV_PREFIX: &str = "/machine/chardev/";

type SharedChardev = Arc<Mutex<Box<dyn Chardev>>>;

struct SwitchableInner {
    backend: SharedChardev,
    rx_cb: Option<ByteCb>,
}

/// Chardev proxy that allows swapping the underlying backend cleanly
/// before or after device realization while preserving the UART input
/// callback.
///
/// The inner backend handle is cloned out before invoking `Chardev` methods
/// so `SwitchableInner`'s mutex is never held across backend I/O or callbacks.
struct SwitchableChardev {
    inner: Arc<Mutex<SwitchableInner>>,
}

impl SwitchableChardev {
    fn backend_handle(&self) -> SharedChardev {
        Arc::clone(&self.inner.lock().expect("chardev lock").backend)
    }
}

impl Drop for SwitchableChardev {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.rx_cb = None;
            inner.backend = Arc::new(Mutex::new(Box::new(NullChardev)));
        }
    }
}

impl Chardev for SwitchableChardev {
    fn read(&mut self) -> Option<u8> {
        let backend = self.backend_handle();
        let res = backend.lock().expect("chardev backend lock").read();
        res
    }

    fn write(&mut self, data: u8) {
        let backend = self.backend_handle();
        backend.lock().expect("chardev backend lock").write(data);
    }

    fn can_read(&self) -> bool {
        let backend = self.backend_handle();
        let res = backend.lock().expect("chardev backend lock").can_read();
        res
    }

    fn start_input(&mut self, cb: ByteCb) {
        let backend = {
            let mut inner = self.inner.lock().expect("chardev lock");
            inner.rx_cb = Some(Arc::clone(&cb));
            Arc::clone(&inner.backend)
        };
        backend
            .lock()
            .expect("chardev backend lock")
            .start_input(cb);
    }
}

/// One `-serial` backend selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerialSpec {
    /// Host terminal.
    Stdio,
    /// Discard output, no input.
    Null,
    /// Write output to a host file.
    File(PathBuf),
    /// Bidirectional host named pipe.
    Pipe(PathBuf),
}

impl FromStr for SerialSpec {
    type Err = PlatformError;

    fn from_str(spec: &str) -> Result<Self, PlatformError> {
        let bad = |reason| PlatformError::InvalidSerialSpec {
            spec: spec.to_string(),
            reason,
        };
        match spec {
            "stdio" => return Ok(Self::Stdio),
            "null" => return Ok(Self::Null),
            _ => {}
        }
        if let Some(path) = spec.strip_prefix("file:") {
            if path.is_empty() {
                return Err(bad("file: needs a path"));
            }
            return Ok(Self::File(PathBuf::from(path)));
        }
        if let Some(path) = spec.strip_prefix("pipe:") {
            if path.is_empty() {
                return Err(bad("pipe: needs a path"));
            }
            return Ok(Self::Pipe(PathBuf::from(path)));
        }
        Err(bad("expected stdio, null, file:<path> or pipe:<path>"))
    }
}

impl SerialSpec {
    fn open(
        &self,
        quit_cb: Option<&Arc<dyn Fn() + Send + Sync>>,
        monitor_cb: Option<&ByteCb>,
    ) -> std::io::Result<Box<dyn Chardev>> {
        Ok(match self {
            Self::Stdio => {
                let mut stdio = StdioChardev::new();
                if let Some(cb) = quit_cb {
                    stdio.set_quit_cb(Arc::clone(cb));
                }
                if let Some(cb) = monitor_cb {
                    stdio.set_monitor_cb(Arc::clone(cb));
                }
                Box::new(stdio)
            }
            Self::Null => Box::new(NullChardev),
            Self::File(path) => Box::new(FileChardev::create(path)?),
            Self::Pipe(path) => Box::new(PipeChardev::open(path)?),
        })
    }
}

enum Slot {
    Pending,
    Taken,
    Parked(CharFrontend),
}

/// The backend chosen for every `/aliases/serialN` node.
///
/// It doubles as the [`ChardevResolver`] handed to the devices. A backend
/// is opened when its device takes the frontend; a device may be looked up
/// by node path or by `/machine/chardev/<node name>`.
pub struct SerialBackends {
    assigned: Vec<(String, SerialSpec)>,
    slots: Mutex<BTreeMap<String, Slot>>,
    handles: Mutex<BTreeMap<String, Arc<Mutex<SwitchableInner>>>>,
    custom: Mutex<BTreeMap<String, Box<dyn Chardev>>>,
    quit_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    monitor_cb: Option<ByteCb>,
}

impl SerialBackends {
    /// Attaches optional Ctrl+A X quit and Ctrl+A C monitor callbacks used
    /// when a `SerialSpec::Stdio` backend is opened.
    #[must_use]
    pub fn with_stdio_hooks(
        mut self,
        quit_cb: Option<Arc<dyn Fn() + Send + Sync>>,
        monitor_cb: Option<ByteCb>,
    ) -> Self {
        self.quit_cb = quit_cb;
        self.monitor_cb = monitor_cb;
        self
    }

    /// Node path and backend of every serial alias, in alias order.
    #[must_use]
    pub fn assignments(&self) -> &[(String, SerialSpec)] {
        &self.assigned
    }

    /// Backend assigned to the node at `node_path`.
    #[must_use]
    pub fn backend(&self, node_path: &str) -> Option<&SerialSpec> {
        self.assigned
            .iter()
            .find(|(p, _)| p == node_path)
            .map(|(_, s)| s)
    }

    /// Installs a custom [`Chardev`] backend for `/aliases/serial{index}`.
    ///
    /// If the serial device has not yet been probed, the custom backend is
    /// queued and handed out during probe without opening the default spec.
    /// If the device is already realized, the underlying backend is swapped
    /// in place and receives the existing UART RX callback immediately.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::SerialBackend`] when `index` has no
    /// corresponding `/aliases/serialN` entry.
    pub fn install_custom_chardev(
        &self,
        index: usize,
        chardev: Box<dyn Chardev>,
    ) -> Result<(), PlatformError> {
        let Some((path, _)) = self.assigned.get(index) else {
            return Err(PlatformError::SerialBackend {
                node: format!("serial{index}"),
                reason: format!("serial alias serial{index} not found"),
            });
        };
        let existing = self
            .handles
            .lock()
            .expect("serial handles poisoned")
            .get(path)
            .cloned();
        if let Some(handle) = existing {
            let new_backend: SharedChardev = Arc::new(Mutex::new(chardev));
            let rx_cb = {
                let mut inner = handle.lock().expect("chardev lock");
                inner.backend = Arc::clone(&new_backend);
                inner.rx_cb.clone()
            };
            if let Some(cb) = rx_cb {
                new_backend
                    .lock()
                    .expect("chardev backend lock")
                    .start_input(cb);
            }
            return Ok(());
        }
        self.custom
            .lock()
            .expect("serial custom poisoned")
            .insert(path.clone(), chardev);
        Ok(())
    }

    fn node_key(&self, path: &str) -> Option<&str> {
        if let Some((p, _)) = self.assigned.iter().find(|(p, _)| p == path) {
            return Some(p);
        }
        let name = path.strip_prefix(CHARDEV_PREFIX)?;
        self.assigned
            .iter()
            .find(|(p, _)| p.rsplit('/').next() == Some(name))
            .map(|(p, _)| p.as_str())
    }
}

impl Drop for SerialBackends {
    fn drop(&mut self) {
        if let Ok(mut handles) = self.handles.lock() {
            for (_, handle) in std::mem::take(&mut *handles) {
                if let Ok(mut inner) = handle.lock() {
                    inner.rx_cb = None;
                    inner.backend = Arc::new(Mutex::new(Box::new(NullChardev)));
                }
            }
        }
    }
}

impl std::fmt::Debug for SerialBackends {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerialBackends")
            .field("assigned", &self.assigned)
            .finish_non_exhaustive()
    }
}

impl ChardevResolver for SerialBackends {
    fn take_frontend(
        &self,
        path: &str,
    ) -> Result<CharFrontend, ChardevResolveError> {
        let key = self
            .node_key(path)
            .ok_or_else(|| ChardevResolveError::UnknownPath(path.into()))?;
        let mut slots = self.slots.lock().expect("serial slots poisoned");
        let slot = slots.get_mut(key).expect("slot exists for every node");
        match std::mem::replace(slot, Slot::Taken) {
            Slot::Parked(frontend) => Ok(frontend),
            Slot::Taken => {
                Err(ChardevResolveError::BackendUnavailable(path.to_string()))
            }
            Slot::Pending => {
                let custom = self
                    .custom
                    .lock()
                    .expect("serial custom poisoned")
                    .remove(key);
                let backend = if let Some(b) = custom {
                    b
                } else {
                    let spec = self.backend(key).expect("assigned node");
                    match spec
                        .open(self.quit_cb.as_ref(), self.monitor_cb.as_ref())
                    {
                        Ok(b) => b,
                        Err(err) => {
                            *slot = Slot::Pending;
                            eprintln!("serial backend of {key}: {err}");
                            return Err(
                                ChardevResolveError::BackendUnavailable(
                                    path.to_string(),
                                ),
                            );
                        }
                    }
                };
                let handle = Arc::new(Mutex::new(SwitchableInner {
                    backend: Arc::new(Mutex::new(backend)),
                    rx_cb: None,
                }));
                self.handles
                    .lock()
                    .expect("serial handles poisoned")
                    .insert(key.to_string(), Arc::clone(&handle));
                Ok(CharFrontend::new(Box::new(SwitchableChardev {
                    inner: handle,
                })))
            }
        }
    }

    fn put_frontend(
        &self,
        path: &str,
        frontend: CharFrontend,
    ) -> Result<(), ChardevResolveError> {
        let key = self
            .node_key(path)
            .ok_or_else(|| ChardevResolveError::UnknownPath(path.into()))?;
        let mut slots = self.slots.lock().expect("serial slots poisoned");
        let slot = slots.get_mut(key).expect("slot exists for every node");
        match slot {
            Slot::Taken => {
                *slot = Slot::Parked(frontend);
                Ok(())
            }
            _ => Err(ChardevResolveError::BackendAlreadyInstalled(
                path.to_string(),
            )),
        }
    }
}

fn dt_err(path: &str, source: machina_dt::DtError) -> PlatformError {
    PlatformError::Devicetree {
        node: path.to_string(),
        source,
    }
}

/// Parses repeated `-serial` values.
///
/// # Errors
///
/// Returns an error naming the first rejected spec.
pub fn parse_serial_specs<S: AsRef<str>>(
    specs: &[S],
) -> Result<Vec<SerialSpec>, PlatformError> {
    specs.iter().map(|s| s.as_ref().parse()).collect()
}

/// Node `/chosen/stdout-path` points at, if any.
fn stdout_node(tree: &DeviceTree) -> Option<NodeId> {
    let chosen = tree.node_by_path("/chosen")?;
    let value = tree.get_str(chosen, "stdout-path").ok()?;
    // Drop the `:options` suffix, then follow an alias name if given.
    let target = value.split(':').next().unwrap_or(value);
    if target.starts_with('/') {
        return tree.node_by_path(target);
    }
    let aliases = tree.node_by_path("/aliases")?;
    let path = tree.get_str(aliases, target).ok()?;
    tree.node_by_path(path)
}

/// Collects `/aliases/serialN` as `(alias name, target path)` by index.
fn serial_aliases(
    tree: &DeviceTree,
) -> Result<Vec<(String, String)>, PlatformError> {
    let Some(aliases) = tree.node_by_path("/aliases") else {
        return Ok(Vec::new());
    };
    let names = tree
        .property_names(aliases)
        .map_err(|e| dt_err("/aliases", e))?;
    let mut found = Vec::new();
    for name in names {
        let Some(index) = name
            .strip_prefix("serial")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let path = tree
            .get_str(aliases, name)
            .map_err(|e| dt_err("/aliases", e))?;
        found.push((index, name.to_string(), path.to_string()));
    }
    found.sort();
    Ok(found.into_iter().map(|(_, n, p)| (n, p)).collect())
}

/// Chooses a backend for every `/aliases/serialN` node.
///
/// Explicit `specs` map onto `serial0`, `serial1`, ... in order and the
/// aliases beyond them get null. With no specs the `stdout-path` node gets
/// stdio under `nographic` and every other serial node gets null.
///
/// # Errors
///
/// Returns an error naming the alias or the counts when an alias points at
/// a node that does not exist, or when more specs than aliases are given.
pub fn resolve_serials(
    tree: &DeviceTree,
    specs: &[SerialSpec],
    nographic: bool,
) -> Result<SerialBackends, PlatformError> {
    let aliases = serial_aliases(tree)?;
    let mut nodes = Vec::with_capacity(aliases.len());
    for (alias, path) in &aliases {
        let node = tree.node_by_path(path).ok_or_else(|| {
            PlatformError::SerialAliasDangling {
                alias: alias.clone(),
                path: path.clone(),
            }
        })?;
        nodes.push((path.clone(), node));
    }
    if specs.len() > nodes.len() {
        return Err(PlatformError::TooManySerials {
            specs: specs.len(),
            aliases: nodes.len(),
        });
    }
    let stdout = stdout_node(tree);
    let assigned: Vec<(String, SerialSpec)> = nodes
        .into_iter()
        .enumerate()
        .map(|(i, (path, node))| {
            let spec = match specs.get(i) {
                Some(spec) => spec.clone(),
                None if specs.is_empty()
                    && nographic
                    && stdout == Some(node) =>
                {
                    SerialSpec::Stdio
                }
                None => SerialSpec::Null,
            };
            (path, spec)
        })
        .collect();
    let slots = assigned
        .iter()
        .map(|(path, _)| (path.clone(), Slot::Pending))
        .collect();
    Ok(SerialBackends {
        assigned,
        slots: Mutex::new(slots),
        handles: Mutex::new(BTreeMap::new()),
        custom: Mutex::new(BTreeMap::new()),
        quit_cb: None,
        monitor_cb: None,
    })
}
