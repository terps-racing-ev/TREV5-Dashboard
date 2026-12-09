"""Read-only WebSocket stream for frames received by the dashboard."""

import asyncio
import json
import socket
import threading
import time
from collections import OrderedDict
from dataclasses import dataclass, field
from typing import Any
from uuid import uuid4

import uvicorn
from fastapi import FastAPI, WebSocket, WebSocketDisconnect

HISTORY_SECONDS = 5
MAX_HISTORY_FRAMES = 16_384
SEND_BATCH_SIZE = 128


@dataclass(eq=False)
class Subscriber:
    loop: asyncio.AbstractEventLoop
    ready: asyncio.Event = field(default_factory=asyncio.Event)
    waiting: bool = False


class CANStream:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._subscribers: set[Subscriber] = set()
        self._stream_id = uuid4().hex
        self._last_sequence = 0
        self._history: OrderedDict[int, tuple[float, str]] = OrderedDict()
        app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None)
        app.add_api_websocket_route("/ws/can", self._connect)
        self._server = uvicorn.Server(uvicorn.Config(
            app, ws_max_size=4096, ws_max_queue=4, timeout_graceful_shutdown=2,
        ))

    def start(self, host: str, port: int) -> None:
        self._socket = socket.create_server((host, port))
        self._thread = threading.Thread(
            target=self._server.run, kwargs={"sockets": [self._socket]}, name="CAN-WebSocket", daemon=True,
        )
        self._thread.start()
        print(f"CAN stream listening at ws://{host}:{port}/ws/can")

    def stop(self) -> None:
        self._server.should_exit = True
        self._thread.join(timeout=4)
        self._socket.close()

    def publish(self, frame: dict[str, Any]) -> None:
        """Called by the CAN receive threads. Never waits on network I/O."""
        with self._lock:
            sequence = self._last_sequence + 1
            payload = json.dumps(
                {**frame, "seq": sequence, "stream_id": self._stream_id},
                separators=(",", ":"), ensure_ascii=False, allow_nan=False,
            )
            now = time.monotonic()
            self._history[sequence] = (now, payload)
            self._last_sequence = sequence
            self._expire(now)
            for subscriber in self._subscribers:
                if subscriber.waiting:
                    subscriber.waiting = False
                    subscriber.loop.call_soon_threadsafe(subscriber.ready.set)

    def _expire(self, now: float) -> None:
        while self._history:
            oldest_time, _ = next(iter(self._history.values()))
            if len(self._history) <= MAX_HISTORY_FRAMES and now - oldest_time < HISTORY_SECONDS:
                break
            self._history.popitem(last=False)

    async def _connect(self, websocket: WebSocket) -> None:
        after = websocket.query_params.get("after")
        stream_id = websocket.query_params.get("stream_id")
        resume = after is not None or stream_id is not None
        if resume and (
            not stream_id or after is None or len(after) > 20
            or not after.isascii() or not after.isdecimal()
        ):
            await websocket.close(code=1008)
            return

        subscriber = Subscriber(asyncio.get_running_loop())
        with self._lock:
            self._expire(time.monotonic())
            next_sequence = self._last_sequence + 1
            reset = None
            if resume:
                cursor = int(after)
                if stream_id != self._stream_id or cursor > self._last_sequence:
                    reset = "stream_changed" if stream_id != self._stream_id else "invalid_cursor"
                    next_sequence = None
                else:
                    next_sequence = cursor + 1
            self._subscribers.add(subscriber)
        try:
            await websocket.accept()
            if reset:
                await websocket.send_json({"type": "can.reset", "reason": reset, "stream_id": self._stream_id})
            sender = asyncio.create_task(self._send(websocket, subscriber, next_sequence))
            receiver = asyncio.create_task(websocket.receive())
            try:
                done, _ = await asyncio.wait((sender, receiver), return_when=asyncio.FIRST_COMPLETED)
                if sender in done:
                    sender.result()
                if receiver in done and receiver.result()["type"] == "websocket.receive":
                    sender.cancel()
                    await asyncio.gather(sender, return_exceptions=True)
                    await websocket.close(code=1008, reason="CAN stream is read-only")
            finally:
                sender.cancel()
                receiver.cancel()
                await asyncio.gather(sender, receiver, return_exceptions=True)
        except WebSocketDisconnect:
            pass
        finally:
            with self._lock:
                self._subscribers.remove(subscriber)

    async def _send(self, websocket: WebSocket, subscriber: Subscriber, next_sequence: int | None) -> None:
        while True:
            with self._lock:
                self._expire(time.monotonic())
                oldest = next(iter(self._history), self._last_sequence + 1)
                if next_sequence is None:
                    next_sequence = oldest
                dropped = max(0, oldest - next_sequence)
                next_sequence += dropped
                end = min(next_sequence + SEND_BATCH_SIZE, self._last_sequence + 1)
                payloads = [self._history[seq][1] for seq in range(next_sequence, end)]
                if not payloads and not dropped:
                    subscriber.ready.clear()
                    subscriber.waiting = True

            if dropped:
                await websocket.send_json({"type": "can.dropped", "count": dropped})
            for payload in payloads:
                await websocket.send_text(payload)
            next_sequence = end
            if payloads:
                await asyncio.sleep(0)
            elif not dropped:
                await subscriber.ready.wait()
