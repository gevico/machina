import os
import re
import sys

_script_dir = os.path.dirname(os.path.abspath(__file__))
if _script_dir not in sys.path:
    sys.path.insert(0, _script_dir)

import gdb


def _has_pretty_printer(scope, name):
    return any(
        getattr(printer, "name", None) == name
        for printer in getattr(scope, "pretty_printers", [])
    )


def _check_rust_pretty_printers():
    try:
        import gdb_lookup
    except ImportError:
        return False
    try:
        objfile = gdb.current_objfile()
        progspace = gdb.current_progspace()
        if (
            (objfile is not None and _has_pretty_printer(objfile, "rust"))
            or _has_pretty_printer(progspace, "rust")
        ):
            return True
        gdb_lookup.register_printers(
            objfile if objfile is not None else progspace
        )
    except Exception:
        try:
            progspace = gdb.selected_inferior().progspace
            if _has_pretty_printer(progspace, "rust"):
                return True
            gdb_lookup.register_printers(progspace)
        except Exception:
            return False
    return True


def _read_workspace_version():
    cargo_toml = os.path.join(_script_dir, "..", "..", "Cargo.toml")
    try:
        with open(cargo_toml, encoding="utf-8") as f:
            text = f.read()
        match = re.search(
            r'^version\s*=\s*"([^"]+)"', text, flags=re.MULTILINE
        )
        if match:
            return match.group(1)
    except OSError:
        pass
    return "unknown"


class MachinaVersion(gdb.Command):
    def __init__(self):
        super().__init__("machina-version", gdb.COMMAND_USER)

    def invoke(self, arg, from_tty):
        gdb.write(f"Machina {_read_workspace_version()}\n")


def _register():
    MachinaVersion()

    loaded = []
    warnings = []
    for name in ("printers", "runtime", "commands"):
        try:
            mod = __import__(f"helper.{name}", fromlist=[name])
            if hasattr(mod, "register"):
                mod.register()
            loaded.append(name)
        except Exception as err:
            warnings.append(f"{name}: {err}")
    return loaded, warnings


if getattr(gdb, "_machina_helpers_loaded", False):
    gdb.write("Machina GDB helpers already loaded.\n")
else:
    _rust_pp = _check_rust_pretty_printers()
    _loaded, _warnings = _register()
    gdb._machina_helpers_loaded = True

    for w in _warnings:
        gdb.write(f"Warning: failed to load helper module: {w}\n")

    _tag = "rust-pp: active" if _rust_pp else "rust-pp: off"
    _mods = ", ".join(_loaded) if _loaded else "core only"
    gdb.write(
        f"Machina GDB helpers loaded ({_mods}). [{_tag}]. "
        "Type 'machina-version' or 'help user-defined' to inspect.\n"
    )
