"""Run one marimo notebook to completion, for a NotebookJob.

The notebook runs like a CacheJob runs it: in its own environment, synced from
its PEP 723 header by the workspace's sandbox backend (or on this interpreter
for a notebook without a header, like marimo run), with this image's marimo
overlaid, from the workspace root. It runs as a script, as `python notebook.py`
would: every cell in dependency order, stopping at the first one to raise.

The exit status is the verdict, and the NotebookJob's status is built from it
(`EXIT_*` below, which the controller matches): 0 when every cell ran,
otherwise non-zero with a one-paragraph summary of why (the cell, the exception
and the line that raised it) in `--termination-log`. The full traceback goes to
the log as usual.

With `--module`, that Python module runs instead, as `python -m <module>
<notebook>` in the same environment and directory: for a caller that imports
the notebook's definitions and drives them itself. A `SystemExit` with a string
fails the run with that string as its summary. A module may also report a
transient failure, one a new run may not meet: it writes its summary to the
file `$KUBIMO_SUMMARY_FILE` names and exits with `EXIT_TRANSIENT` (75,
`EX_TEMPFAIL`), and the run fails with that status and summary (reason
TransientError). Only a module gets that status: a notebook's own exit is
never more than a NotebookError.

The notebook is never edited: the workspace may be mounted read-only.
"""

import argparse
import asyncio
import logging
import os
import random
import signal
import subprocess
import sys
import tempfile
import threading
import traceback
from pathlib import Path

logger = logging.getLogger("kubimo_exec")

_LOG_LEVEL_CHOICES = ["debug", "info", "warn", "warning", "error", "critical"]

# The exit codes the controller maps to a NotebookJob's Failed reason
# (controller/src/controllers/notebook_job/apply_status.rs). A contract: keep
# both sides in step.
EXIT_OK = 0
# A cell raised, or the notebook's process died some other way: NotebookError.
EXIT_NOTEBOOK_ERROR = 1
# argparse's own, for a bad command line.
EXIT_USAGE = 2
# No marimo notebook at the path: NotebookNotFound.
EXIT_NOT_FOUND = 3
# Its environment could not be synced: EnvironmentFailed.
EXIT_ENVIRONMENT = 4
# With --module, the module reported a transient failure (sysexits'
# EX_TEMPFAIL): TransientError, which its caller may retry.
EXIT_TRANSIENT = 75
# Its process was SIGKILLed while this one lived on, which in a pod means the
# OOM killer: OOMKilled. 128 + SIGKILL, a literal for the controller's test.
EXIT_KILLED = 137

# The env var naming the file a module writes its summary to, for a
# transient failure (or any other it exits with a bare status for).
SUMMARY_FILE_ENV = "KUBIMO_SUMMARY_FILE"

# kubelet reads at most 4 KiB of a termination message; the controller keeps
# this much of it (MAX_MESSAGE_LEN in its notebook_job/apply_status.rs).
_MAX_SUMMARY = 2048
# Lines of the notebook process's stderr kept for a summary when it died
# without writing one, out of at most this many of its last bytes.
_STDERR_TAIL = 20
_STDERR_TAIL_BYTES = 8192
# How much of the child's stderr is forwarded at a time: whatever is there,
# up to this, newline or not (a progress bar redraws with `\r` alone).
_FORWARD_CHUNK = 65536
# Seconds before the one retry of a failed environment sync, picked at random:
# a runner pod may be syncing the same environment.
_RETRY_DELAY = (1, 5)


class Failed(Exception):
    """The run failed; `code` is the exit status, the message its summary."""

    def __init__(self, code: int, message: str):
        super().__init__(message)
        self.code = code


def _truncated(text: str) -> str:
    text = text.strip()
    encoded = text.encode("utf-8")
    if len(encoded) <= _MAX_SUMMARY:
        return text
    return encoded[: _MAX_SUMMARY - 3].decode("utf-8", errors="ignore") + "…"


def _tail(text: str, lines: int = _STDERR_TAIL) -> str:
    return "\n".join(text.strip().splitlines()[-lines:])


def resolve_notebook(root: Path, notebook: str) -> Path:
    """The notebook at `notebook` relative to `root`, refusing a path that
    leaves it (`..`, an absolute path, a symlink out) or is not a marimo
    notebook."""
    from marimo._server.files.directory_scanner import is_marimo_app

    root = root.resolve()
    if os.path.isabs(notebook) or ".." in Path(notebook).parts:
        raise Failed(EXIT_NOT_FOUND, f"{notebook}: not a path inside the workspace")
    path = (root / notebook).resolve()
    if not path.is_relative_to(root):
        raise Failed(EXIT_NOT_FOUND, f"{notebook}: not a path inside the workspace")
    if not path.is_file():
        raise Failed(EXIT_NOT_FOUND, f"{notebook}: no such notebook in the workspace")
    if not is_marimo_app(str(path)):
        raise Failed(EXIT_NOT_FOUND, f"{notebook}: not a marimo notebook")
    return path


async def _sync_once(path: Path, backend: str):
    from marimo._environments import backends

    return await backends.sync_notebook_async(str(path), backend=backend)


async def plan_launch(path: Path, args: list[str], backend: str, *, name: str):
    """Plan `python <args>` in the notebook's environment, as cache.py does;
    a sync that fails twice fails the run with EXIT_ENVIRONMENT."""
    from marimo._environments import backends, script_metadata
    from marimo._environments.errors import EnvironmentManagerError
    from marimo._environments.overlay import runtime_overlay

    if script_metadata.loads(path.read_text(encoding="utf-8")) is None:
        return backends.launch_fallback(args)
    try:
        try:
            environment = await _sync_once(path, backend)
        # pixi's `install --help` probe gives up with a TimeoutError of its own.
        except (EnvironmentManagerError, TimeoutError) as error:
            delay = random.uniform(*_RETRY_DELAY)
            logger.warning(
                f"Syncing the environment of {name} failed, retrying in "
                f"{delay:.1f}s: {_tail(str(error)) or 'timed out'}"
            )
            await asyncio.sleep(delay)
            environment = await _sync_once(path, backend)
    except (EnvironmentManagerError, TimeoutError) as error:
        raise Failed(
            EXIT_ENVIRONMENT,
            f"{name}: syncing its environment failed: "
            f"{_tail(str(error), 10) or 'timed out'}",
        ) from error
    return backends.launch(environment, args, backend=backend, overlay=runtime_overlay())


class _Tail:
    """The last `limit` bytes written to it."""

    def __init__(self, limit: int = _STDERR_TAIL_BYTES):
        self.limit = limit
        self.data = bytearray()

    def append(self, chunk: bytes) -> None:
        self.data += chunk
        if len(self.data) > self.limit:
            del self.data[: len(self.data) - self.limit]

    def text(self) -> str:
        return _tail(self.data.decode("utf-8", errors="replace"))


def _forward(stream, sink, tail: _Tail):
    """Copy the child's stderr to ours as it comes, in chunks of whatever is
    there (never waiting for a newline that may not come), keeping a
    byte-bounded tail."""
    while chunk := stream.read1(_FORWARD_CHUNK):
        sink.write(chunk)
        sink.flush()
        tail.append(chunk)
    stream.close()


def run_worker(
    argv, env, cwd: Path, summary_path: Path, name: str, module: str | None = None
) -> None:
    """Run the worker; return if it succeeded, else raise `Failed` with the
    summary it wrote, or with what its exit says when it wrote none.

    With a module, its stderr never becomes the summary (it may have printed
    anything there; the log has it all), and its `EXIT_TRANSIENT` is the
    run's."""
    tail = _Tail()
    process = subprocess.Popen(
        list(argv),
        env=dict(env),
        cwd=str(cwd),
        stdin=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    forwarder = threading.Thread(
        target=_forward, args=(process.stderr, sys.stderr.buffer, tail), daemon=True
    )
    forwarder.start()
    returncode = process.wait()
    forwarder.join(timeout=5)
    if returncode == 0:
        return
    try:
        summary = summary_path.read_text(encoding="utf-8").strip()
    except OSError:
        summary = ""
    stderr_tail = "" if module else f"\n{tail.text()}"
    if returncode < 0:
        signum = -returncode
        try:
            signame = signal.Signals(signum).name
        except ValueError:
            signame = f"signal {signum}"
        if signum == signal.SIGKILL:
            raise Failed(
                EXIT_KILLED,
                summary
                or f"{name}: its process was killed (SIGKILL), most likely for "
                "running out of memory",
            )
        raise Failed(
            EXIT_NOTEBOOK_ERROR,
            summary or f"{name}: its process was killed by {signame}{stderr_tail}",
        )
    if module and returncode == EXIT_TRANSIENT:
        raise Failed(
            EXIT_TRANSIENT,
            summary or f"{name}: {module} reported a transient failure",
        )
    # Whatever the code: only the parent's own exits name other verdicts.
    raise Failed(
        EXIT_NOTEBOOK_ERROR,
        summary or f"{name}: exited with code {returncode}{stderr_tail}",
    )


async def run_notebook(
    root: Path, notebook: str, backend: str, log_level: str, module: str | None = None
) -> None:
    path = resolve_notebook(root, notebook)
    with tempfile.TemporaryDirectory(prefix="kubimo-exec-") as scratch:
        summary_path = Path(scratch) / "summary"
        # `--flag=value` throughout, so a notebook named `-odd.py` is still a
        # value, never an option.
        args = [
            os.path.abspath(__file__),
            f"--one={path}",
            f"--name={notebook}",
            f"--summary={summary_path}",
            f"--log-level={log_level}",
        ]
        if module:
            args.append(f"--module={module}")
        logger.info(f"Syncing the environment of {notebook}")
        plan = await plan_launch(path, args, backend, name=notebook)
        logger.info(f"Running {module} on {notebook}" if module else f"Running {notebook}")
        # From the workspace root, like the runner's kernels and cache.py:
        # relative paths resolve as they do in the live notebook.
        run_worker(plan.argv, plan.env, root.resolve(), summary_path, notebook, module)
    logger.info(f"Ran {notebook}")


# ---------------------------------------------------------------------------
# The worker: runs inside the notebook's environment.
# ---------------------------------------------------------------------------


def describe_failure(app, name: str, error: BaseException) -> str:
    """One paragraph on where `error` came from: the notebook, the cell (by
    name, or position when unnamed), the exception, and the cell's line that
    raised it."""
    from marimo._ast.compiler import cell_id_from_filename

    cell_ids = list(app._cell_manager.cell_ids())
    frames = traceback.extract_tb(error.__traceback__)
    where = None
    for frame in frames:
        cell_id = cell_id_from_filename(frame.filename)
        if cell_id is None or cell_id not in cell_ids:
            continue
        # The outermost frame in a cell is the cell being run, the innermost
        # where it raised; a function from another cell is still that cell's.
        if where is None:
            where = (cell_id, frame)
        last = (cell_id, frame)
    exception = "".join(traceback.format_exception_only(type(error), error)).strip()
    if where is None:
        return f"{name}: {exception}"
    cell_id, _ = where
    data = app._cell_manager.cell_data_at(cell_id)
    label = (
        f"cell {data.name!r}"
        if data.name and data.name.strip("_")
        else f"cell #{cell_ids.index(cell_id) + 1}"
    )
    summary = f"{name}: {label} raised {exception}"
    raised_in, frame = last
    source = app._cell_manager.cell_data_at(raised_in).code.splitlines()
    if frame.lineno and 0 < frame.lineno <= len(source):
        line = source[frame.lineno - 1].strip()
        if line:
            summary += f"\n  at: {line}"
    return summary


def run_module(
    module: str, path: Path, name: str, fail, summary_path: Path | None = None
) -> int:
    """Run `module` as `python -m module <path>` would; its exit status.

    It finds the summary file in `$KUBIMO_SUMMARY_FILE`, for a failure it
    exits with a bare status for (`EXIT_TRANSIENT`, or any other integer
    status, whose summary then stands over a generic one)."""
    import importlib.util
    import runpy

    try:
        found = importlib.util.find_spec(module) is not None
    except ImportError:  # a parent package is missing
        found = False
    if not found:
        return fail(f"{name}: cannot run {module}: no such module in the notebook's environment")
    sys.argv = [module, str(path)]
    if summary_path is not None:
        os.environ[SUMMARY_FILE_ENV] = str(summary_path)
    try:
        runpy.run_module(module, run_name="__main__", alter_sys=True)
    except SystemExit as error:
        if error.code is None or error.code == 0:
            return EXIT_OK
        if error.code == EXIT_TRANSIENT:
            # The module's summary, if it wrote one, stands as written.
            return EXIT_TRANSIENT
        if isinstance(error.code, str):
            # sys.exit("why"): the module's own verdict, as it put it.
            return fail(error.code)
        if isinstance(error.code, int) and _has_summary(summary_path):
            # sys.exit(n) after writing its summary: that summary stands.
            return EXIT_NOTEBOOK_ERROR
        return fail(f"{name}: {module} exited with {error.code!r}")
    except BaseException as error:  # noqa: BLE001 -- the verdict is ours to give
        traceback.print_exc()
        exception = "".join(traceback.format_exception_only(type(error), error)).strip()
        return fail(f"{name}: {module} raised {exception}")
    return EXIT_OK


def _has_summary(path: Path | None) -> bool:
    try:
        return path is not None and bool(path.read_text(encoding="utf-8").strip())
    except OSError:
        return False


def run_one(path: Path, name: str, summary_path: Path | None, module: str | None = None) -> int:
    """Run the notebook at `path` as a script, or `module` on it; its exit
    status."""
    from marimo._ast.load import load_app

    # As `python notebook.py` would: the notebook's directory first on the
    # path, so it imports its workspace neighbours, and never this script's,
    # whose modules (cache, kubimo_walk) would shadow the notebook's own.
    script_dir = os.path.dirname(os.path.abspath(__file__))
    sys.path[:] = [entry for entry in sys.path if os.path.abspath(entry or ".") != script_dir]
    sys.path.insert(0, str(path.parent))
    sys.argv = [str(path)]

    # Any failure is EXIT_NOTEBOOK_ERROR: the parent reads only zero or not,
    # so nothing the notebook does can pose as one of its other verdicts.
    def fail(message: str) -> int:
        if summary_path is not None:
            try:
                summary_path.write_text(_truncated(message), encoding="utf-8")
            except OSError:
                pass
        return EXIT_NOTEBOOK_ERROR

    if module:
        return run_module(module, path, name, fail, summary_path)

    app = None
    try:
        app = load_app(path)
        if app is None:
            return fail(f"{name}: not a marimo notebook")
        app.run()
    except SystemExit as error:
        # A cell's `sys.exit()` ends the run with its code, as it would end
        # `python notebook.py`.
        if error.code is None or error.code == 0:
            return EXIT_OK
        traceback.print_exc()
        return fail(f"{name}: exited with {error.code!r}")
    except BaseException as error:  # noqa: BLE001 -- the verdict is ours to give
        traceback.print_exc()
        if app is None:
            exception = "".join(traceback.format_exception_only(type(error), error)).strip()
            return fail(f"{name}: cannot load the notebook: {exception}")
        return fail(describe_failure(app, name, error))
    return EXIT_OK


def write_termination_log(path: Path | None, message: str) -> None:
    if path is None:
        return
    try:
        path.write_text(_truncated(message), encoding="utf-8")
    except OSError as error:
        logger.warning(f"Could not write the termination log: {error}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log-level", default="info", choices=_LOG_LEVEL_CHOICES)
    parser.add_argument(
        "--backend",
        default="uv",
        choices=("uv", "pixi"),
        help="The sandbox backend the workspace's runners build environments with.",
    )
    parser.add_argument(
        "--notebook",
        help="The notebook to run, relative to the workspace root.",
    )
    parser.add_argument(
        "--module",
        help="A Python module to run on the notebook instead of the notebook.",
    )
    parser.add_argument(
        "--termination-log",
        type=Path,
        help="Where to write why the run failed.",
    )
    # The worker's own arguments.
    parser.add_argument("--one", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--name", help=argparse.SUPPRESS)
    parser.add_argument("--summary", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("root", nargs="?", default=".", help="The workspace root.")
    args = parser.parse_args(argv)
    logging.basicConfig(level=args.log_level.upper())

    if args.one is not None:
        return run_one(args.one, args.name or args.one.name, args.summary, args.module)

    if not args.notebook:
        parser.error("--notebook is required")
    try:
        asyncio.run(
            run_notebook(
                Path(args.root), args.notebook, args.backend, args.log_level, args.module
            )
        )
    except Failed as failure:
        logger.error(f"Failed: {failure}")
        write_termination_log(args.termination_log, str(failure))
        return failure.code
    except Exception as error:  # noqa: BLE001 -- a summary beats a bare exit
        logger.exception("Running the notebook failed")
        exception = "".join(traceback.format_exception_only(type(error), error)).strip()
        write_termination_log(args.termination_log, f"{args.notebook}: {exception}")
        return EXIT_NOTEBOOK_ERROR
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
