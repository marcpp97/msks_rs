"""pytest plugin: run the original's API tests against msksd (Rust).

The original's API tests build the FastAPI app in-process and talk to it
through ``httpx.ASGITransport``. This plugin replaces that transport with one
that starts a real ``msksd`` (with the testkit's fake cloud-hypervisor) and
forwards every request over HTTPS. Tests that only look at HTTP answers then
exercise the Rust daemon; tests that reach into Python internals (the stub
microvm's ``calls``, ``app.state``, the Python model) cannot pass and show up
as failures to be classed as N/A in docs/test-parity.tsv.

    pytest -p msks_rs_adapter -o addopts="" test_api.py

Environment: MSKSD_BIN, FAKE_CH_BIN (paths); MSKS_ADAPTER_TOKEN (bearer token
the tests use, default ``test-token``). Not run in the authoring environment:
the first run is the coordinator's.
"""

import os
import shutil
import socket
import subprocess
import tempfile
import time

import httpx

TOKEN = os.environ.get("MSKS_ADAPTER_TOKEN", "test-token")


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class RustTransport(httpx.AsyncBaseTransport):
    """Drop-in for ``httpx.ASGITransport(app=...)`` that targets msksd."""

    def __init__(self, app=None, **_ignored) -> None:
        self._dir: str | None = None
        self._proc: subprocess.Popen | None = None
        self._inner: httpx.AsyncHTTPTransport | None = None
        self._port = 0

    def _start(self) -> None:
        if self._proc is not None:
            return
        self._dir = tempfile.mkdtemp(prefix="msks-adapter-")
        self._port = _free_port()
        env = dict(
            os.environ,
            MSKSD_STATE_DIR=self._dir,
            MSKSD_SOCKET=os.path.join(self._dir, "s.sock"),
            MSKSD_HOST="127.0.0.1",
            MSKSD_PORT=str(self._port),
            MSKSD_BOOTSTRAP_TOKEN=TOKEN,
            MSKSD_CLOUD_HYPERVISOR=os.environ["FAKE_CH_BIN"],
        )
        self._proc = subprocess.Popen(
            [os.environ["MSKSD_BIN"], "serve"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 15
        sock = os.path.join(self._dir, "s.sock")
        ca = os.path.join(self._dir, "msks-ca.pem")
        while not (os.path.exists(sock) and os.path.exists(ca)):
            if time.time() > deadline or self._proc.poll() is not None:
                raise RuntimeError("msksd did not come up")
            time.sleep(0.05)
        time.sleep(0.2)
        self._inner = httpx.AsyncHTTPTransport(verify=False)

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        self._start()
        assert self._inner is not None
        body = await request.aread()
        headers = [
            (k, v) for k, v in request.headers.raw if k.lower() != b"host"
        ]
        forwarded = httpx.Request(
            request.method,
            request.url.copy_with(scheme="https", host="127.0.0.1", port=self._port),
            headers=headers,
            content=body,
        )
        return await self._inner.handle_async_request(forwarded)

    async def aclose(self) -> None:
        if self._inner is not None:
            await self._inner.aclose()
            self._inner = None
        if self._proc is not None:
            self._proc.terminate()
            try:
                self._proc.wait(10)
            except subprocess.TimeoutExpired:
                self._proc.kill()
            self._proc = None
        if self._dir:
            shutil.rmtree(self._dir, ignore_errors=True)
            self._dir = None


httpx.ASGITransport = RustTransport  # type: ignore[misc,assignment]
