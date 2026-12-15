"""kubimo_exec.py: a NotebookJob's verdict is its exit status, and why it
failed is in its termination log.

Most notebooks here have no PEP 723 header, so they run on this interpreter
(as marimo run would run them) and need no environment sync; the `image`
tests at the bottom sync real environments with the real uv and pixi, from a
read-only workspace, as a NotebookJob's pod does.
"""

import os
import signal
import stat
import subprocess
import sys
from pathlib import Path

import kubimo_exec
import pytest
from marimo._environments import backends
from marimo._environments.errors import EnvironmentManagerError

EXEC_SCRIPT = Path(__file__).parent / "kubimo_exec.py"

HEADER = """# /// script
# requires-python = "==3.12.*"
# dependencies = [
#     "marimo",
# ]
# ///
"""


def notebook(*cells: str, header: str = "") -> str:
    """A marimo notebook of `cells`, each given as `def ...:` source."""
    body = "\n\n".join(f"@app.cell\n{cell.strip()}\n" for cell in cells)
    return (
        f"{header}import marimo\n\napp = marimo.App()\n\n\n{body}\n\n"
        'if __name__ == "__main__":\n    app.run()\n'
    )


PASSES = notebook(
    """
def _():
    x = 21
    return (x,)
""",
    """
def answer(x):
    y = x * 2
    assert y == 42
    return (y,)
""",
)

RAISES = notebook(
    """
def _():
    x = 1
    return (x,)
""",
    """
def check(x):
    def helper():
        raise ValueError(f"bad x {x}")
    helper()
    return
""",
)


def _workspace(tmp_path: Path, files: dict[str, str]) -> Path:
    root = tmp_path / "workspace"
    root.mkdir()
    for name, text in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return root


def _run(
    root: Path, name: str, tmp_path: Path, *, backend="uv", env=None, timeout=300, module=None
):
    """Run the script as start.sh does; its exit code and termination log."""
    log = tmp_path / "termination-log"
    result = subprocess.run(
        [
            sys.executable,
            str(EXEC_SCRIPT),
            "--backend",
            backend,
            f"--termination-log={log}",
            f"--notebook={name}",
            *([f"--module={module}"] if module else []),
            str(root),
        ],
        capture_output=True,
        text=True,
        timeout=timeout,
        env={**os.environ, **(env or {})},
        check=False,
    )
    message = log.read_text() if log.exists() else None
    return result, message


def test_a_notebook_that_runs_through_exits_zero(tmp_path):
    root = _workspace(tmp_path, {"nb.py": PASSES})
    result, message = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_OK, result.stderr
    assert message is None


def test_a_raising_cell_fails_the_run_and_says_where(tmp_path):
    root = _workspace(tmp_path, {"verify/nb.py": RAISES})
    result, message = _run(root, "verify/nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert message.startswith("verify/nb.py: cell 'check' raised ValueError: bad x 1")
    # The line of the cell that raised, from the function it defined.
    assert 'at: raise ValueError(f"bad x {x}")' in message
    # The full traceback still goes to the log.
    assert "Traceback" in result.stderr


def test_an_unnamed_cell_is_named_by_its_position(tmp_path):
    raises = notebook(
        "def _():\n    x = 1\n    return (x,)",
        "def _(x):\n    1 / (x - 1)\n    return",
    )
    root = _workspace(tmp_path, {"nb.py": raises})
    result, message = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert message.startswith("nb.py: cell #2 raised ZeroDivisionError")
    assert "at: 1 / (x - 1)" in message


def test_the_cells_after_a_failure_do_not_run(tmp_path):
    marker = tmp_path / "ran"
    raises = notebook(
        "def _():\n    x = 1\n    raise RuntimeError('stop')\n    return (x,)",
        f"def _(x):\n    open({str(marker)!r}, 'w').close()\n    return",
    )
    root = _workspace(tmp_path, {"nb.py": raises})
    result, _ = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert not marker.exists()


def test_mo_stop_is_not_a_failure(tmp_path):
    stops = notebook(
        "def _():\n    import marimo as mo\n    return (mo,)",
        "def _(mo):\n    mo.stop(True)\n    raise RuntimeError('unreachable')\n    return",
    )
    root = _workspace(tmp_path, {"nb.py": stops})
    result, _ = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_OK, result.stderr


@pytest.mark.parametrize(
    "code, ok", [(0, True), (None, True), (3, False), (75, False), ("no", False)]
)
def test_sys_exit_ends_the_run_with_its_code(tmp_path, code, ok):
    exits = notebook(f"def _():\n    import sys\n    sys.exit({code!r})\n    return")
    root = _workspace(tmp_path, {"nb.py": exits})
    result, message = _run(root, "nb.py", tmp_path)
    if ok:
        assert result.returncode == kubimo_exec.EXIT_OK, result.stderr
    else:
        # Never the code itself: 3 would read as NotebookNotFound, 75 as
        # TransientError, which only a module may claim.
        assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
        assert message == f"nb.py: exited with {code!r}"


def test_a_process_that_dies_without_a_word_still_fails(tmp_path):
    dies = notebook("def _():\n    import os\n    os._exit(4)\n    return")
    root = _workspace(tmp_path, {"nb.py": dies})
    result, message = _run(root, "nb.py", tmp_path)
    # 4 is EXIT_ENVIRONMENT's, which the notebook does not get to claim.
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert message.startswith("nb.py: exited with code 4")


def test_a_killed_process_reads_as_out_of_memory(tmp_path):
    killed = notebook(
        "def _():\n    import os, signal\n    os.kill(os.getpid(), signal.SIGKILL)\n    return"
    )
    root = _workspace(tmp_path, {"nb.py": killed})
    result, message = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_KILLED == 128 + signal.SIGKILL
    assert "SIGKILL" in message and "memory" in message


@pytest.mark.parametrize(
    "name, why",
    [
        ("missing.py", "no such notebook in the workspace"),
        ("plain.py", "not a marimo notebook"),
        ("../outside.py", "not a path inside the workspace"),
        ("/etc/passwd", "not a path inside the workspace"),
        ("escape/nb.py", "not a path inside the workspace"),
    ],
)
def test_only_a_notebook_inside_the_workspace_runs(tmp_path, name, why):
    (tmp_path / "outside.py").write_text(PASSES)
    (tmp_path / "elsewhere").mkdir()
    (tmp_path / "elsewhere" / "nb.py").write_text(PASSES)
    root = _workspace(tmp_path, {"plain.py": "print('hello')\n"})
    (root / "escape").symlink_to(tmp_path / "elsewhere")
    result, message = _run(root, name, tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOT_FOUND, result.stderr
    assert message == f"{name}: {why}"


def test_the_notebook_runs_from_the_workspace_root_with_its_neighbours(tmp_path):
    uses = notebook(
        """
def _():
    import os, sys
    import helpers
    assert helpers.VALUE == 7
    assert open("data/input.txt").read() == "hi"
    # Never the image's scripts, which would shadow the notebook's modules.
    assert not any(os.path.exists(os.path.join(p or ".", "kubimo_exec.py")) for p in sys.path), sys.path
    return
"""
    )
    root = _workspace(
        tmp_path,
        {"nbs/nb.py": uses, "nbs/helpers.py": "VALUE = 7\n", "data/input.txt": "hi"},
    )
    result, message = _run(root, "nbs/nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_OK, (result.stderr, message)


DRIVER = """
import sys
from pathlib import Path

from marimo._ast.load import load_app

path = Path(sys.argv[1])
assert path.is_absolute() and path.name == "nb.py", sys.argv
assert Path.cwd().name == "workspace", Path.cwd()
assert load_app(path) is not None
mode = Path("mode.txt").read_text().strip()
if mode == "reject":
    sys.exit("nb.py: rejected, for a reason of the driver's own")
if mode == "raise":
    raise ValueError("driver broke")
if mode == "transient":
    import os
    Path(os.environ["KUBIMO_SUMMARY_FILE"]).write_text("platform unreachable, try again")
    sys.exit(75)
if mode == "transient-silent":
    sys.exit(75)
if mode == "transient-hard":
    import os
    Path(os.environ["KUBIMO_SUMMARY_FILE"]).write_text("gone")
    os._exit(75)
if mode == "exit-with-summary":
    import os
    Path(os.environ["KUBIMO_SUMMARY_FILE"]).write_text("3 of 5 checks failed")
    sys.exit(3)
if mode == "exit-silent":
    sys.exit(3)
if mode == "leak":
    import os
    print("hidden answer 42", file=sys.stderr, flush=True)
    os._exit(5)
"""


@pytest.mark.parametrize(
    "mode, code, expected",
    [
        ("ok", kubimo_exec.EXIT_OK, None),
        ("reject", kubimo_exec.EXIT_NOTEBOOK_ERROR, "nb.py: rejected, for a reason of the driver's own"),
        ("raise", kubimo_exec.EXIT_NOTEBOOK_ERROR, "nb.py: driver raised ValueError: driver broke"),
        ("transient", kubimo_exec.EXIT_TRANSIENT, "platform unreachable, try again"),
        ("transient-hard", kubimo_exec.EXIT_TRANSIENT, "gone"),
        (
            "transient-silent",
            kubimo_exec.EXIT_TRANSIENT,
            "nb.py: driver reported a transient failure",
        ),
        # A bare status keeps the summary the module wrote, if it wrote one.
        ("exit-with-summary", kubimo_exec.EXIT_NOTEBOOK_ERROR, "3 of 5 checks failed"),
        ("exit-silent", kubimo_exec.EXIT_NOTEBOOK_ERROR, "nb.py: driver exited with 3"),
        # A module's stderr is in the log, never in the summary.
        ("leak", kubimo_exec.EXIT_NOTEBOOK_ERROR, "nb.py: exited with code 5"),
    ],
)
def test_a_module_runs_on_the_notebook_in_its_place(tmp_path, mode, code, expected):
    # RAISES would fail the run if its cells ran: the module runs instead.
    root = _workspace(tmp_path, {"nb.py": RAISES, "driver.py": DRIVER, "mode.txt": mode})
    result, message = _run(root, "nb.py", tmp_path, module="driver")
    assert result.returncode == code, (result.stderr, message)
    assert message == expected


ODD_DRIVER = """
import sys
from pathlib import Path

assert Path(sys.argv[1]).name == "-odd.py", sys.argv
"""


@pytest.mark.parametrize("module", [None, "driver"])
def test_a_notebook_named_like_an_option_still_runs(tmp_path, module):
    # Admission allows a path starting with `-`: it is a value all the way down.
    root = _workspace(tmp_path, {"-odd.py": PASSES, "driver.py": ODD_DRIVER})
    result, message = _run(root, "-odd.py", tmp_path, module=module)
    assert result.returncode == kubimo_exec.EXIT_OK, (result.stderr, message)


def test_a_notebook_named_like_an_option_still_says_where_it_failed(tmp_path):
    root = _workspace(tmp_path, {"-odd.py": RAISES})
    result, message = _run(root, "-odd.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR, result.stderr
    assert message.startswith("-odd.py: cell 'check' raised ValueError"), message


def test_a_notebook_cannot_claim_a_transient_failure(tmp_path):
    dies = notebook("def _():\n    import os\n    os._exit(75)\n    return")
    root = _workspace(tmp_path, {"nb.py": dies})
    result, message = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert message.startswith("nb.py: exited with code 75")


def test_stderr_is_forwarded_as_it_comes_without_waiting_for_a_newline():
    import io
    import threading

    read, write = os.pipe()
    stream = os.fdopen(read, "rb")
    sink = io.BytesIO()
    tail = kubimo_exec._Tail(limit=16)
    forwarder = threading.Thread(target=kubimo_exec._forward, args=(stream, sink, tail))
    forwarder.start()
    os.write(write, b"progress 10%\r")
    for _ in range(100):
        if sink.getvalue():
            break
        threading.Event().wait(0.05)
    # Forwarded while the writer is still going, with no newline in sight.
    assert sink.getvalue() == b"progress 10%\r"
    os.write(write, b"x" * 100000 + b"\rdone\n")
    os.close(write)
    forwarder.join(timeout=5)
    assert len(sink.getvalue()) == len(b"progress 10%\r") + 100000 + len(b"\rdone\n")
    # The tail is bounded in bytes, whatever the lines.
    assert len(tail.data) == 16
    assert tail.text().endswith("done")


def test_a_missing_module_fails_the_run(tmp_path):
    root = _workspace(tmp_path, {"nb.py": PASSES})
    result, message = _run(root, "nb.py", tmp_path, module="no_such_driver.main")
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert message.startswith("nb.py: cannot run no_such_driver.main"), message


def test_a_read_only_workspace_runs_and_is_left_as_it_was(tmp_path):
    if os.geteuid() == 0:
        pytest.skip("root writes through read-only permissions")
    root = _workspace(tmp_path, {"nb.py": PASSES})
    before = sorted(p.relative_to(root) for p in root.rglob("*"))
    for path in [root, *root.rglob("*")]:
        mode = path.stat().st_mode
        path.chmod(mode & ~(stat.S_IWUSR | stat.S_IWGRP | stat.S_IWOTH))
    try:
        result, _ = _run(root, "nb.py", tmp_path)
    finally:
        root.chmod(0o755)
    assert result.returncode == kubimo_exec.EXIT_OK, result.stderr
    assert sorted(p.relative_to(root) for p in root.rglob("*")) == before
    assert (root / "nb.py").read_text() == PASSES


def test_a_long_summary_is_truncated(tmp_path):
    raises = notebook("def _():\n    raise ValueError('x' * 10000)\n    return")
    root = _workspace(tmp_path, {"nb.py": raises})
    result, message = _run(root, "nb.py", tmp_path)
    assert result.returncode == kubimo_exec.EXIT_NOTEBOOK_ERROR
    assert len(message.encode()) <= 2048
    assert message.endswith("…")


def test_an_environment_that_does_not_sync_fails_the_run(tmp_path, monkeypatch):
    """Both attempts fail: EXIT_ENVIRONMENT, naming the notebook."""
    attempts = []

    async def sync_notebook_async(path, *, backend):
        attempts.append((Path(path).name, backend))
        raise EnvironmentManagerError("pixi could not solve: nope==1")

    monkeypatch.setattr(backends, "sync_notebook_async", sync_notebook_async)
    monkeypatch.setattr(kubimo_exec, "_RETRY_DELAY", (0, 0))
    root = _workspace(tmp_path, {"nb.py": notebook("def _():\n    return", header=HEADER)})
    log = tmp_path / "termination-log"
    code = kubimo_exec.main(
        ["--backend", "pixi", f"--termination-log={log}", "--notebook=nb.py", str(root)]
    )
    assert code == kubimo_exec.EXIT_ENVIRONMENT
    assert attempts == [("nb.py", "pixi"), ("nb.py", "pixi")]
    assert log.read_text() == "nb.py: syncing its environment failed: pixi could not solve: nope==1"


def test_a_sync_that_fails_once_is_retried(tmp_path, monkeypatch):
    attempts = []

    async def sync_notebook_async(path, *, backend):
        attempts.append(backend)
        if len(attempts) == 1:
            raise EnvironmentManagerError("raced a runner")
        return "environment"

    def launch(environment, args, *, backend, overlay):
        assert environment == "environment"
        return backends.launch_fallback(args)

    monkeypatch.setattr(backends, "sync_notebook_async", sync_notebook_async)
    monkeypatch.setattr(backends, "launch", launch)
    monkeypatch.setattr(kubimo_exec, "_RETRY_DELAY", (0, 0))
    root = _workspace(tmp_path, {"nb.py": notebook("def _():\n    return", header=HEADER)})
    assert kubimo_exec.main(["--backend", "uv", "--notebook=nb.py", str(root)]) == 0
    assert attempts == ["uv", "uv"]


def test_a_notebook_is_required(tmp_path):
    with pytest.raises(SystemExit) as exited:
        kubimo_exec.main([str(tmp_path)])
    assert exited.value.code == kubimo_exec.EXIT_USAGE


# ---------------------------------------------------------------------------
# In the built image: real environments, from a read-only workspace.
# ---------------------------------------------------------------------------


@pytest.fixture(params=["uv", "pixi"])
def backend(request):
    return request.param


def _read_only(root: Path):
    for path in [root, *root.rglob("*")]:
        path.chmod(path.stat().st_mode & ~(stat.S_IWUSR | stat.S_IWGRP | stat.S_IWOTH))


@pytest.mark.image
@pytest.mark.parametrize("cells, verdict", [(PASSES, 0), (RAISES, 1)], ids=["passes", "raises"])
def test_a_notebook_with_a_header_runs_in_its_environment(tmp_path, backend, cells, verdict):
    # The header puts the notebook in its own environment, which the fork is
    # overlaid on; the workspace is read-only, as a NotebookJob mounts it.
    source = HEADER + cells
    root = _workspace(tmp_path, {"nb.py": source})
    _read_only(root)
    try:
        result, message = _run(root, "nb.py", tmp_path, backend=backend)
    finally:
        root.chmod(0o755)
    assert result.returncode == verdict, result.stderr
    assert (root / "nb.py").read_text() == source
    if verdict:
        assert message.startswith("nb.py: cell 'check' raised ValueError: bad x 1")


@pytest.mark.image
def test_start_sh_runs_a_notebook_job(tmp_path):
    root = _workspace(tmp_path, {"nb.py": HEADER + RAISES, "ok.py": HEADER + PASSES})
    for name, verdict in [("ok.py", 0), ("nb.py", 1), ("gone.py", 3)]:
        result = subprocess.run(
            ["bash", "/setup/start.sh", "--notebook", name, "exec"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=300,
            env={**os.environ, "KUBIMO_SANDBOX": "uv"},
            check=False,
        )
        assert result.returncode == verdict, (name, result.stderr)
    result = subprocess.run(
        ["bash", "/setup/start.sh", "exec"], cwd=root, capture_output=True, text=True
    )
    assert result.returncode == 2
    assert "exec needs --notebook" in result.stderr
