import gdb


class Command(gdb.Command):
    def __init__(self, name, handler):
        super().__init__(name, gdb.COMMAND_USER)
        self._handler = handler

    def invoke(self, arg, from_tty):
        self._handler(arg)


class Function(gdb.Function):
    def __init__(self, name, handler):
        super().__init__(name)
        self._handler = handler

    def invoke(self, *args):
        return self._handler(*args)


def to_pointer(value):
    addr = int(value.address) if value.address is not None else None
    if addr is None:
        return value
    return gdb.Value(addr).cast(value.type.pointer())


def parse_int_arg(arg, name):
    text = arg.strip()
    if not text:
        raise ValueError(f"missing {name}")
    try:
        return int(text, 0)
    except ValueError as err:
        raise ValueError(f"invalid {name} '{text}'") from err


def eval_expr(expr):
    return gdb.parse_and_eval(expr)


def write_error(message):
    gdb.write(f"Error: {message}\n")


def _format_cell(value, width, align):
    text = str(value)
    if width is None:
        return text
    if align == "<":
        return text.ljust(width)
    return text.rjust(width)


def write_table(columns, rows):
    gdb.write(
        "  ".join(
            _format_cell(header, width, align)
            for header, width, align in columns
        )
        + "\n"
    )
    for row in rows:
        gdb.write(
            "  ".join(
                _format_cell(value, width, align)
                for value, (_header, width, align) in zip(row, columns)
            )
            + "\n"
        )
