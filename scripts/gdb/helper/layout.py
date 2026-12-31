import re

import gdb


class IntrospectionError(Exception):
    pass


_type_cache = {}


def lookup_type(type_name):
    if type_name in _type_cache:
        return _type_cache[type_name]
    try:
        rust_type = gdb.lookup_type(type_name)
        _type_cache[type_name] = rust_type
        return rust_type
    except gdb.error:
        return None


def read_global(symbol_name):
    try:
        sym = gdb.lookup_static_symbol(symbol_name)
        if sym is not None:
            return sym.value()
    except (gdb.error, AttributeError):
        pass

    try:
        return gdb.parse_and_eval(f"&{symbol_name}").dereference()
    except gdb.error:
        pass

    try:
        addr_out = gdb.execute(f"info address {symbol_name}", to_string=True)
        match = re.search(r"(0x[0-9a-fA-F]+)", addr_out)
        if match is None:
            return None
        type_out = gdb.execute(f"ptype {symbol_name}", to_string=True)
        type_match = re.match(r"type\s*=\s*(.*)", type_out.strip(), re.DOTALL)
        if type_match is None:
            return None
        type_str = type_match.group(1).strip().rstrip(";")
        return gdb.parse_and_eval(f"*({type_str} *){match.group(1)}")
    except gdb.error:
        return None


def strip_pointer(value):
    cur = value
    for _ in range(4):
        code = cur.type.strip_typedefs().code
        if code in (gdb.TYPE_CODE_PTR, gdb.TYPE_CODE_REF):
            if int(cur) == 0:
                raise IntrospectionError("null pointer")
            cur = cur.dereference()
        else:
            break
    return cur


def _get_pp(val):
    try:
        return gdb.default_visualizer(val)
    except Exception:
        return None


def _pp_children(pp):
    try:
        return list(pp.children())
    except Exception:
        return None


def _pp_to_string(pp):
    try:
        result = pp.to_string()
        if result is None:
            return None
        if isinstance(result, str):
            return result
        if hasattr(result, "value"):
            length = result.length
            if length == 0:
                return ""
            encoding = result.encoding or "utf-8"
            return result.value().string(
                encoding, errors="replace", length=length
            )
        return str(result)
    except Exception:
        return None


def _read_integer_leaf(value, depth=0):
    if depth > 8:
        raise IntrospectionError("nested scalar wrapper is too deep")

    try:
        return int(value)
    except (gdb.error, TypeError, ValueError):
        pass

    for field_name in ("__0", "0", "value", "v"):
        try:
            return _read_integer_leaf(value[field_name], depth + 1)
        except (gdb.error, KeyError, IntrospectionError):
            continue

    try:
        fields = value.type.strip_typedefs().fields()
    except (gdb.error, AttributeError):
        fields = []
    if len(fields) == 1:
        try:
            return _read_integer_leaf(value[fields[0]], depth + 1)
        except (gdb.error, KeyError, IntrospectionError):
            pass

    raise IntrospectionError(f"failed to read integer from {value.type}")


def unwrap_atomic(val):
    try:
        return _read_integer_leaf(val["v"]["value"])
    except (gdb.error, KeyError, IntrospectionError):
        pass
    try:
        return _read_integer_leaf(val["v"])
    except (gdb.error, KeyError, IntrospectionError):
        pass
    raise IntrospectionError(f"failed to unwrap atomic {val.type}")


def read_scalar(value):
    try:
        return int(value)
    except (gdb.error, TypeError, ValueError):
        pass
    try:
        return unwrap_atomic(value)
    except IntrospectionError:
        pass
    return _read_integer_leaf(value)


def unwrap_unsafe_cell(cell_val):
    try:
        return cell_val["value"]
    except gdb.error as err:
        raise IntrospectionError(f"failed to unwrap UnsafeCell: {err}")


def unwrap_parking_lot_mutex(mutex_val):
    try:
        state = read_scalar(mutex_val["raw"]["state"])
        locked = (state & 1) != 0
        inner = unwrap_unsafe_cell(mutex_val["data"])
        return (locked, inner)
    except (gdb.error, IntrospectionError) as err:
        raise IntrospectionError(
            f"failed to unwrap parking_lot::Mutex: {err}"
        )


def unwrap_parking_lot_rwlock(rwlock_val):
    try:
        return unwrap_unsafe_cell(rwlock_val["data"])
    except (gdb.error, IntrospectionError) as err:
        raise IntrospectionError(
            f"failed to unwrap parking_lot::RwLock: {err}"
        )


def unwrap_std_mutex(mutex_val):
    try:
        return unwrap_unsafe_cell(mutex_val["data"])
    except (gdb.error, IntrospectionError) as err:
        raise IntrospectionError(f"failed to unwrap std::sync::Mutex: {err}")


def unwrap_std_rwlock(rwlock_val):
    try:
        return unwrap_unsafe_cell(rwlock_val["data"])
    except (gdb.error, IntrospectionError) as err:
        raise IntrospectionError(f"failed to unwrap std::sync::RwLock: {err}")


def unwrap_device_regs(val):
    # COUPLED -> libs/core/src/device_cell.rs
    type_name = str(val.type.strip_typedefs())
    try:
        if "DeviceRegs<" in type_name:
            return unwrap_parking_lot_mutex(val["inner"]["inner"])
        if "DeviceRefCell<" in type_name:
            return unwrap_parking_lot_mutex(val["inner"])
        if "DeviceCell<" in type_name:
            return unwrap_parking_lot_mutex(val["value"])
    except (gdb.error, IntrospectionError) as err:
        raise IntrospectionError(f"failed to unwrap DeviceRegs: {err}")
    raise IntrospectionError(f"not a device cell wrapper: {type_name}")


def unwrap_box(box_val):
    for path in (
        ("pointer",),
        ("__0", "pointer", "pointer"),
        ("0", "pointer", "pointer"),
        ("ptr", "pointer", "pointer"),
    ):
        cur = box_val
        ok = True
        for name in path:
            try:
                cur = cur[name]
            except (gdb.error, KeyError):
                ok = False
                break
        if ok:
            if int(cur) == 0:
                raise IntrospectionError("null Box pointer")
            return cur.dereference()
    return strip_pointer(box_val)


def unwrap_arc(arc_val):
    pp = _get_pp(arc_val)
    if pp is not None:
        children = _pp_children(pp)
        if children is not None:
            for name, child in children:
                if name in ("value", "data"):
                    return child

    for path in (
        ("ptr", "pointer", "pointer"),
        ("ptr", "pointer"),
    ):
        cur = arc_val
        ok = True
        for name in path:
            try:
                cur = cur[name]
            except (gdb.error, KeyError):
                ok = False
                break
        if ok:
            if int(cur) == 0:
                raise IntrospectionError("null Arc pointer")
            return cur.dereference()["data"]

    raise IntrospectionError(f"failed to unwrap Arc: {arc_val.type}")


def unwrap_option(option_val):
    failed = object()

    def some_payload(active):
        for field_name in ("__0", "0"):
            try:
                return active[field_name]
            except (gdb.error, KeyError):
                continue
        try:
            fields = active.type.fields()
        except (gdb.error, AttributeError):
            fields = []
        if len(fields) == 1:
            try:
                return active[fields[0]]
            except (gdb.error, KeyError):
                pass
        return active

    def from_tagged():
        try:
            fields = option_val.type.fields()
            if not fields:
                return (False, None)
            content = option_val[fields[0]]
            cfields = content.type.fields()
            if not cfields:
                return (False, None)
            if len(cfields) == 1:
                active = cfields[0]
            else:
                idx = int(content[cfields[0]]) + 1
                if idx < 1 or idx >= len(cfields):
                    return failed
                active = cfields[idx]
            if active.name == "None":
                return (False, None)
            return (True, some_payload(content[active]))
        except (gdb.error, KeyError, TypeError, ValueError):
            return failed

    def from_direct():
        try:
            for field in option_val.type.fields():
                if field.name == "Some":
                    return (True, some_payload(option_val[field]))
        except (gdb.error, KeyError, TypeError):
            pass
        return failed

    res = from_tagged()
    if res is not failed:
        return res
    res = from_direct()
    if res is not failed:
        return res

    pp = _get_pp(option_val)
    if pp is not None:
        children = _pp_children(pp)
        if children:
            return (True, children[0][1])
        text = _pp_to_string(pp)
        if text is not None and text.strip() == "None":
            return (False, None)

    raise IntrospectionError(f"failed to unwrap Option: {option_val.type}")


def read_vec(vec_val):
    pp = _get_pp(vec_val)
    if pp is not None:
        children = _pp_children(pp)
        if children is not None:
            return [child for _name, child in children]

    try:
        length = int(vec_val["len"])
        buf = vec_val["buf"]
        data_ptr = None
        for path in (
            ("inner", "ptr", "pointer", "pointer"),
            ("ptr", "pointer", "pointer"),
            ("ptr", "pointer"),
        ):
            cur = buf
            ok = True
            for name in path:
                try:
                    cur = cur[name]
                except (gdb.error, KeyError):
                    ok = False
                    break
            if ok:
                data_ptr = cur
                break
        if data_ptr is not None:
            return [data_ptr[i] for i in range(length)]
    except (gdb.error, KeyError, TypeError):
        pass

    raise IntrospectionError(f"failed to read Vec: {vec_val.type}")


def read_rust_string(str_val):
    pp = _get_pp(str_val)
    if pp is not None:
        text = _pp_to_string(pp)
        if text is not None:
            return text.strip('"')
    try:
        vec_val = str_val["vec"]
        elems = read_vec(vec_val)
        return bytes(int(b) & 0xFF for b in elems).decode(
            "utf-8", errors="replace"
        )
    except (gdb.error, KeyError, IntrospectionError):
        pass
    try:
        ptr = str_val["data_ptr"]
        length = int(str_val["length"])
        return ptr.string("utf-8", errors="replace", length=length)
    except (gdb.error, KeyError):
        return "<unknown>"


def vtable_symbol_name(fat_ptr_or_arc):
    for path in (
        ("ptr", "pointer", "vtable"),
        ("vtable", "pointer"),
        ("vtable",),
    ):
        cur = fat_ptr_or_arc
        ok = True
        for name in path:
            try:
                cur = cur[name]
            except (gdb.error, KeyError):
                ok = False
                break
        if ok:
            try:
                addr = int(cur)
                if addr == 0:
                    continue
                info = gdb.execute(f"info symbol {addr}", to_string=True)
                if "No symbol" not in info:
                    return info.strip()
            except (gdb.error, TypeError, ValueError):
                continue
    return None
