# Aloe Code's Python kernel (graph/kernel.rs). One JSON message per line on stdin and stdout.
# User code never touches that channel: its stdin is empty and its stdout is the log.
import ast, asyncio, base64, inspect, io, json, linecache, math, os, re, subprocess, sys, threading, time, traceback, types

_in = os.fdopen(os.dup(0), "r", encoding="utf-8")
_out = os.fdopen(os.dup(1), "w", encoding="utf-8", newline="\n")
_null = os.open(os.devnull, os.O_RDONLY)
os.dup2(_null, 0)
os.dup2(2, 1)
sys.stdin = open(os.devnull, encoding="utf-8")
sys.path.insert(0, os.getcwd())
os.environ.setdefault("MPLBACKEND", "Agg")

TEXT_LIMIT = 100_000
TABLE_ROWS = 200
JSON_LIMIT = 200_000
EXPORT_LIMIT = 16_000_000

_lock = threading.Lock()


def _send(message):
    line = json.dumps(message, ensure_ascii=True)
    with _lock:
        _out.write(line + "\n")
        _out.flush()


class _Stream(io.TextIOBase):
    encoding = "utf-8"

    def __init__(self, name):
        self._name = name

    def writable(self):
        return True

    def write(self, text):
        if text:
            _send({"type": "stream", "name": self._name, "text": str(text)})
        return len(text)


sys.stdout, sys.stderr = _Stream("stdout"), _Stream("stderr")

_main = types.ModuleType("__main__")
sys.modules["__main__"] = _main
_ns = _main.__dict__
_ns["__builtins__"] = __builtins__
_values = {}
_loop = asyncio.new_event_loop()
asyncio.set_event_loop(_loop)


class _TooBig(Exception):
    pass


def _plain(value, depth=0):
    """The JSON form of a value, for a cell in another language."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if depth > 60:
        raise TypeError("it is nested too deeply")
    module = type(value).__module__.split(".")[0]
    if module == "pandas":
        if hasattr(value, "to_json"):
            orient = {"orient": "records"} if type(value).__name__ == "DataFrame" else {}
            return json.loads(value.to_json(date_format="iso", **orient))
        return str(value)
    if module == "numpy" and hasattr(value, "tolist"):
        return _plain(value.tolist(), depth + 1)
    if isinstance(value, dict):
        return {str(k): _plain(v, depth + 1) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_plain(v, depth + 1) for v in value]
    if hasattr(value, "__dataclass_fields__") and not isinstance(value, type):
        return {k: _plain(getattr(value, k), depth + 1) for k in value.__dataclass_fields__}
    if hasattr(value, "isoformat"):
        return value.isoformat()
    raise TypeError(f"a {type(value).__name__} has no JSON form")


def _table(frame):
    head = frame.head(TABLE_ROWS)
    if type(frame).__name__ == "Series":
        head = head.to_frame()
    data = json.loads(head.to_json(orient="split", date_format="iso"))
    columns = [str(c) for c in data["columns"]]
    rows = [dict(zip(columns, row)) for row in data["data"]]
    return {"schema": {"fields": [{"name": c} for c in columns]}, "data": rows, "total": int(len(frame))}


def _bundle(value):
    """What a cell shows for a value, as a notebook mime bundle."""
    data = {}
    try:
        text = repr(value)
    except Exception as error:
        text = f"<{type(value).__name__}: repr failed: {error}>"
    data["text/plain"] = text if len(text) <= TEXT_LIMIT else text[:TEXT_LIMIT] + "…"
    if type(value).__module__.split(".")[0] == "pandas" and type(value).__name__ in ("DataFrame", "Series"):
        try:
            data["application/vnd.dataresource+json"] = _table(value)
        except Exception:
            pass
    elif isinstance(value, (list, dict, tuple)):
        try:
            plain = _plain(value)
            if len(json.dumps(plain)) <= JSON_LIMIT:
                data["application/json"] = plain
        except Exception:
            pass
    for method, mime in (("_repr_png_", "image/png"), ("_repr_svg_", "image/svg+xml")):
        render = None if isinstance(value, type) else getattr(value, method, None)
        if not callable(render):
            continue
        try:
            shown = render()
        except Exception:
            continue
        if shown:
            data[mime] = base64.b64encode(shown).decode() if isinstance(shown, bytes) else shown
    return data


def _kind(value):
    """The sort of value, for the colour of its pin."""
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, (int, float, complex)):
        return "number"
    if isinstance(value, str):
        return "text"
    module, name = type(value).__module__.split(".")[0], type(value).__name__
    if name == "DataFrame" or (isinstance(value, (list, tuple)) and value and isinstance(value[0], dict)):
        return "table"
    if isinstance(value, (list, tuple, set, frozenset)) or name in ("ndarray", "Series"):
        return "list"
    if isinstance(value, dict):
        return "object"
    if callable(value):
        return "function"
    if module in ("matplotlib", "PIL"):
        return "image"
    return "number" if module == "numpy" else "object"


def _truthy(value):
    try:
        return bool(value)
    except Exception:  # a DataFrame refuses; what matters is whether it has rows
        try:
            return len(value) > 0
        except Exception:
            return True


def display(*values, **_ignored):
    for value in values:
        _send({"type": "display", "data": _bundle(value)})


_ns["display"] = display


def _figures():
    """Open matplotlib figures become pictures, as in a notebook."""
    plt = sys.modules.get("matplotlib.pyplot")
    if not plt:
        return
    for number in plt.get_fignums():
        figure = plt.figure(number)
        buffer = io.BytesIO()
        figure.savefig(buffer, format="png", bbox_inches="tight", dpi=110)
        plt.close(figure)
        _send({"type": "display", "data": {"image/png": base64.b64encode(buffer.getvalue()).decode(), "text/plain": "<Figure>"}})


def _shell(command):
    process = subprocess.Popen(command, shell=True, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    for line in process.stdout:
        sys.stdout.write(line)
    if process.wait():
        raise RuntimeError(f"`{command}` exited with code {process.returncode}")


_ns["__aloe_shell__"] = _shell


def _magics(code):
    """Jupyter's `!command`, `%pip` and `%matplotlib`. Only tried on code that isn't valid Python."""
    lines = []
    for line in code.split("\n"):
        match = re.match(r"^(\s*)([!%])(.*)$", line)
        if not match:
            lines.append(line)
            continue
        indent, kind, rest = match.groups()
        if kind == "!":
            lines.append(f"{indent}__aloe_shell__({rest.strip()!r})")
        elif rest.startswith("pip "):
            lines.append(f"{indent}__aloe_shell__({(chr(34) + sys.executable + chr(34) + ' -m ' + rest.strip())!r})")
        elif rest.startswith(("matplotlib", "load_ext", "autoreload", "config")):
            lines.append(f"{indent}pass")
        else:
            raise SyntaxError(f"%{rest.split()[0] if rest.split() else ''} isn't supported here")
    return "\n".join(lines)


_FLAGS = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT


def _evaluate(code):
    result = eval(code, _ns)
    return _loop.run_until_complete(result) if code.co_flags & inspect.CO_COROUTINE else result


def _run(name, source):
    filename = f"<cell {name}>"
    try:
        tree = compile(source, filename, "exec", _FLAGS | ast.PyCF_ONLY_AST)
    except SyntaxError:
        if not re.search(r"^\s*[!%]", source, re.M):
            raise
        source = _magics(source)
        tree = compile(source, filename, "exec", _FLAGS | ast.PyCF_ONLY_AST)
    linecache.cache[filename] = (len(source), None, [line + "\n" for line in source.split("\n")], filename)
    last = tree.body.pop() if tree.body and isinstance(tree.body[-1], ast.Expr) else None
    _evaluate(compile(tree, filename, "exec", _FLAGS))
    if last is None:
        return None
    return _evaluate(compile(ast.Expression(last.value), filename, "eval", _FLAGS))


def _error(error):
    # Leave this file's own frames out: the user's trace starts at their cell.
    trace = error.__traceback__
    while trace and not trace.tb_frame.f_code.co_filename.startswith("<cell "):
        trace = trace.tb_next
    lines = traceback.format_exception(type(error), error, trace)
    return {"ename": type(error).__name__, "evalue": str(error), "traceback": "".join(lines).rstrip()}


def _handle(message):
    if message["op"] == "run":
        for param, given in message["inputs"].items():
            _ns[param] = _values[given["ref"]] if "ref" in given else given["value"]
        _values.pop(message["cell"], None)
        try:
            value = _run(message["name"], message["source"])
            _figures()
        except BaseException as error:
            return {"type": "done", "error": _error(error)}
        _values[message["cell"]] = value
        return {"type": "done", "data": {} if value is None else _bundle(value), "kind": None if value is None else _kind(value), "truthy": _truthy(value)}
    if message["op"] == "export":
        try:
            text = json.dumps(_plain(_values[message["cell"]]))
            if len(text) > EXPORT_LIMIT:
                raise _TooBig("it is over 16 MB as JSON")
            return {"type": "exported", "json": text}
        except Exception as error:
            return {"type": "exported", "error": str(error)}
    return {"type": "done", "error": {"ename": "KernelError", "evalue": "unknown request", "traceback": ""}}


for _line in _in:
    _send(_handle(json.loads(_line)))
os._exit(0)
