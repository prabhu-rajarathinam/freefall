"""Live "listening only" mode: the user asks Live to transcribe without acting.

With the fake Live backend and a local Session: saying "listening only" keeps
the session and user transcripts flowing while tool calls and voice are
refused (and pending tool calls are cancelled); an off phrase resumes normally.
Non-matching phrases (and off phrases before the mode is on) do nothing.
"""

import asyncio
import json
from io import BytesIO
from unittest.mock import AsyncMock

import pytest
from PIL import Image

from freefall.audio.utterance import listen_only_command
from freefall.config import Config
from freefall.live.agent import LISTEN_ONLY_ACK, LISTEN_ONLY_OFF_ACK, LISTEN_ONLY_REFUSED, LiveAgent
from freefall.live.base import LiveEvent
from freefall.live.fake import FakeLiveBackend
from freefall.server.session import Session
from freefall.types import Frame


def jpeg():
    buf = BytesIO()
    Image.new("RGB", (64, 40), "black").save(buf, "JPEG")
    return buf.getvalue()


def live_session(*, speak=True):
    """A local Session with the fake Live backend and a recording client."""
    s = Session(Config(provider="fake:scripted", decider="local", grounder=""), ws=AsyncMock())
    s.ring.push(Frame(jpeg(), 64, 40, s.clock.now()))
    backend = FakeLiveBackend()
    agent = LiveAgent(s, backend, None, None, speak=speak)
    s.live = agent
    act = AsyncMock(return_value=["press enter (ok)"])
    s.live_act = act
    agent._resolve_line = AsyncMock(side_effect=lambda line: (line, None))
    return s, agent, backend, act


def sent_events(s):
    return [json.loads(c.args[0]) for c in s.ws.send.await_args_list if isinstance(c.args[0], str)]


def sent_media(s):
    return [c.args[0] for c in s.ws.send.await_args_list if isinstance(c.args[0], bytes)]


async def settle(agent):
    await asyncio.gather(*list(agent.tasks))


@pytest.mark.parametrize(
    ("text", "command"),
    [
        ("listening only", "on"),
        ("Listening only.", "on"),
        ("  LISTEN ONLY! ", "on"),
        ("listening mode", "on"),
        ("Just listen.", "on"),
        ("stop listening only", "off"),
        ("Stop listening only!", "off"),
        ("listening off", "off"),
        ("normal mode.", "off"),
        ("You can act again.", "off"),
        ("", None),
        ("listen", None),
        ("only listen", None),
        ("listening only on youtube", None),
        ("don't stop listening only", None),
        ("normal mode off", None),
        ("stop", None),
    ],
)
def test_listening_only_phrases_are_whole_utterances(text, command):
    assert listen_only_command(text) == command


def test_listening_only_suppresses_tools_and_voice_and_transcripts_still_arrive():
    async def run():
        s, agent, backend, act = live_session(speak=True)
        await agent._on_event(LiveEvent("transcript_in", text="Listening only!", final=True))
        assert agent.listen_only is True
        events = sent_events(s)
        assert {"role": "agent", "text": LISTEN_ONLY_ACK, "final": True} in [e["data"] for e in events]
        assert any(e["type"] == "live.activity" and e["data"].get("interrupted") for e in events)

        # User transcripts and VAD activity keep flowing while listening only.
        await agent._on_event(LiveEvent("activity", active=True))
        await agent._on_event(LiveEvent("transcript_in", text="what is on screen", final=False))
        await agent._on_event(LiveEvent("transcript_in", text="what is on screen now", final=True))
        user_lines = [
            e["data"] for e in sent_events(s) if e["type"] == "live.transcript" and e["data"]["role"] == "user"
        ]
        assert user_lines[-1] == {"role": "user", "text": "what is on screen now", "final": True}

        # The model's own reply text and voice never reach the client.
        await agent._on_event(LiveEvent("transcript_out", text="Sure, opening it."))
        await agent._on_event(LiveEvent("audio_out", audio=b"\x01\x00" * 240))
        await agent._on_event(LiveEvent("turn_complete"))
        assert agent.agent_text == ""
        assert sent_media(s) == []
        agent_lines = [
            e["data"]["text"] for e in sent_events(s) if e["type"] == "live.transcript" and e["data"]["role"] == "agent"
        ]
        assert agent_lines == [LISTEN_ONLY_ACK]

        # Late or new tool calls are refused and never act.
        await agent._on_event(LiveEvent("tool_call", call_id="c1", name="act", args={"lines": ["press enter"]}))
        await settle(agent)
        act.assert_not_awaited()
        assert backend.results == [("act", {"ok": False, "error": LISTEN_ONLY_REFUSED})]
        assert (await agent.tool_act(["press enter"])) == {"ok": False, "error": LISTEN_ONLY_REFUSED}
        assert (await agent.tool_task("delegate", "do things"))["ok"] is False
        assert (await agent.tool_draw(["circle 10 10 5"]))["ok"] is False
        act.assert_not_awaited()
        return s, agent, backend, act

    asyncio.run(run())


def test_entering_listening_only_cancels_a_pending_tool_call():
    async def run():
        s, agent, backend, act = live_session(speak=True)
        started = asyncio.Event()
        finished = asyncio.Event()

        async def slow_act(lines):
            started.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                finished.set()
                raise

        s.live_act = slow_act
        await agent._on_event(
            LiveEvent("tool_call", call_id="slow", name="act", args={"lines": ["press enter"]})
        )
        await asyncio.wait_for(started.wait(), 2)
        await agent._on_event(LiveEvent("transcript_in", text="listening only", final=True))
        await asyncio.wait_for(finished.wait(), 2)
        await settle(agent)
        assert agent.listen_only is True
        assert not agent.tasks
        stopped = [r for n, r in backend.results if n == "act"]
        assert len(stopped) == 1 and stopped[0]["ok"] is False and "stopped" in stopped[0]["error"]
        # After the mode is on, a new call never starts.
        await agent._on_event(LiveEvent("tool_call", call_id="late", name="act", args={"lines": ["press tab"]}))
        await settle(agent)
        results = [r for n, r in backend.results if n == "act"]
        assert len(results) == 2 and results[-1] == {"ok": False, "error": LISTEN_ONLY_REFUSED}

    asyncio.run(run())


def test_leaving_listening_only_resumes_tools_voice_and_replies():
    async def run():
        s, agent, backend, act = live_session(speak=True)
        await agent._on_event(LiveEvent("transcript_in", text="just listen", final=True))
        assert agent.listen_only is True
        # An off-ish sentence that is not the command keeps the mode on.
        await agent._on_event(LiveEvent("transcript_in", text="stop listening", final=True))
        assert agent.listen_only is True
        await agent._on_event(LiveEvent("transcript_in", text="You can act again.", final=True))
        assert agent.listen_only is False
        events = sent_events(s)
        assert any(
            e["type"] == "live.transcript" and e["data"]["text"] == LISTEN_ONLY_OFF_ACK for e in events
        )

        # Normal replies and voice flow again.
        await agent._on_event(LiveEvent("transcript_out", text="On it."))
        await agent._on_event(LiveEvent("audio_out", audio=b"\x01\x00" * 240))
        await agent._on_event(LiveEvent("turn_complete"))
        assert any(
            e["type"] == "live.transcript"
            and e["data"] == {"role": "agent", "text": "On it.", "final": True}
            for e in sent_events(s)
        )
        assert sent_media(s), "audio_out reaches the client again"

        # Tool calls run again.
        await agent._on_event(
            LiveEvent("tool_call", call_id="c2", name="act", args={"lines": ["press enter"]})
        )
        await settle(agent)
        act.assert_awaited_once_with(["press enter"])
        assert ("act", {"ok": True, "done": ["press enter (ok)"]}) in backend.results

    asyncio.run(run())


@pytest.mark.parametrize(
    "phrase",
    [
        "listening only on youtube",
        "just listen to this video",
        "normal mode off",
        "listening off please",
    ],
)
def test_non_matching_phrases_do_not_trigger_listening_only(phrase):
    async def run():
        s, agent, backend, act = live_session(speak=False)
        await agent._on_event(LiveEvent("transcript_in", text=phrase, final=True))
        assert agent.listen_only is False
        assert LISTEN_ONLY_ACK not in [e["data"].get("text") for e in sent_events(s)]
        await agent._on_event(LiveEvent("tool_call", call_id="c1", name="act", args={"lines": ["press enter"]}))
        await settle(agent)
        act.assert_awaited_once_with(["press enter"])
        assert ("act", {"ok": True, "done": ["press enter (ok)"]}) in backend.results

    asyncio.run(run())


def test_off_phrase_before_on_does_nothing():
    async def run():
        s, agent, backend, act = live_session(speak=False)
        await agent._on_event(LiveEvent("transcript_in", text="normal mode", final=True))
        assert agent.listen_only is False
        assert LISTEN_ONLY_OFF_ACK not in [e["data"].get("text") for e in sent_events(s)]
        await agent._on_event(LiveEvent("tool_call", call_id="c1", name="act", args={"lines": ["press enter"]}))
        await settle(agent)
        act.assert_awaited_once_with(["press enter"])

    asyncio.run(run())
