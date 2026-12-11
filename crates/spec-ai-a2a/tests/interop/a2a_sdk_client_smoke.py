"""Interop smoke: the official a2a-sdk client against a spec-ai A2A server.

Usage: python a2a_sdk_client_smoke.py <base-url> <bearer-token>
"""
import asyncio
import sys
import uuid

import httpx
from a2a.client import ClientConfig, create_client
from a2a.types import (CancelTaskRequest, GetTaskRequest, ListTasksRequest, Message, Part, Role,
                       SendMessageRequest)


def task_of(event):
    for name in ("task", "status_update", "artifact_update", "message"):
        if event.HasField(name):
            return name, getattr(event, name)
    raise AssertionError(f"unexpected event {event}")


async def main(url: str, token: str) -> None:
    http = httpx.AsyncClient(headers={"Authorization": f"Bearer {token}"}, timeout=30)
    for streaming in (False, True):
        client = await create_client(url, ClientConfig(streaming=streaming, httpx_client=http))
        message = Message(message_id=str(uuid.uuid4()), role=Role.ROLE_USER,
                          parts=[Part(text=f"hello from python streaming={streaming}")])
        kinds, task_id = [], None
        async for event in client.send_message(SendMessageRequest(message=message)):
            kind, value = task_of(event)
            kinds.append(kind)
            task_id = task_id or (value.id if kind == "task" else value.task_id)
        print(f"streaming={streaming} events={kinds}")
        task = await client.get_task(GetTaskRequest(id=task_id))
        assert task.status.state == 3, task.status  # TASK_STATE_COMPLETED
        text = task.artifacts[0].parts[0].text
        assert text.startswith("echo: hello from python"), text
        print(f"get_task state=COMPLETED artifact={text!r}")
    listed = await client.list_tasks(ListTasksRequest(page_size=10))
    assert len(listed.tasks) >= 2, listed
    print(f"list_tasks total={listed.total_size}")
    try:
        await client.cancel_task(CancelTaskRequest(id=task_id))
        raise AssertionError("cancel of a completed task must fail")
    except Exception as error:  # noqa: BLE001
        print(f"cancel completed task -> {type(error).__name__}: {error}")
    print("INTEROP OK")


asyncio.run(main(sys.argv[1], sys.argv[2]))
