"""Causal Cairn results and selection of a single development-only patch."""
import json
from datetime import datetime
from types import SimpleNamespace

import pytest

from lab import rsi_committee as committee


PATH = "rust-engine/src/search.rs"
SOURCE = {PATH: "fn step() -> usize { 0 }\n"}
MEMBERS = {s: {"agent_id": s, "execution_id": "one"} for s in committee.MODELS}
CONFIG = {"iteration": 1, "cairn_committee": {"repo": "/collection", "members": MEMBERS}}
SEATS = list(MEMBERS)


def ballots(*orders):
    return {seat: {"ranking": list(order)} for seat, order in zip(SEATS, orders)}


def choices():
    return {i: {"patch": i} for i in "ABC"}


def test_majority_and_split_vote():
    assert committee.elect(choices(), ballots("BAC", "BCA", "ACB")) == "B"
    assert committee.elect(choices(), ballots("ABC", "BCA", "CBA")) == "B"
    cyclic = ballots("ABC", "BCA", "CAB")
    assert committee.elect(dict(reversed(choices().items())), cyclic) == min("ABC", key=committee.sha)


@pytest.mark.parametrize("last", [None, "AB", "AAC", "ACD", "ABCD", ""])
def test_missing_or_invalid_vote_can_never_select_a_patch(last):
    votes = ballots("ABC", "ABC", *([last] if last is not None else []))
    with pytest.raises(committee.Error):
        committee.elect(choices(), votes)


def proposal(i):
    return {"hypothesis": "Change search " + str(i),
            "edits": [{"path": PATH, "before": "{ 0 }", "after": "{ %d }" % i}] if i else []}


@pytest.mark.parametrize("timeout", [90, 900])
def test_round_deadlines_include_preparation_and_roll_unused_time_into_vote(monkeypatch, tmp_path, timeout):
    clock = [1000.0]
    monkeypatch.setattr(committee, "time", SimpleNamespace(monotonic=lambda: clock[0]))

    def source(_):
        clock[0] += 10
        return SOURCE

    def exchange(roster, stage, packet, directory, until):
        if stage == "propose":
            assert until == 1000 + timeout * 2 / 3
            clock[0] += 20
            return {s: proposal(1) for s in SEATS}
        assert stage == "vote" and until - clock[0] == timeout - 30
        return ballots("A", "A", "A")

    monkeypatch.setattr(committee.worker, "_rust_source", source)
    monkeypatch.setattr(committee, "exchange", exchange)
    config = dict(CONFIG, proposal_timeout_seconds=timeout)
    assert committee.propose(None, config, {"case": {"passes": False}}, [], tmp_path)


def test_busy_member_blocks_dispatch_and_is_recorded(monkeypatch, tmp_path):
    clock = [0.0]
    monkeypatch.setattr(committee, "time", SimpleNamespace(
        monotonic=lambda: clock[0], sleep=lambda secs: clock.__setitem__(0, clock[0] + secs)))
    monkeypatch.setattr(committee, "resolve", lambda repo, seat, identity, until:
                        (identity, "busy" if seat == "carbon" else "idle"))
    monkeypatch.setattr(committee, "check_capacity", lambda: pytest.fail("cannot dispatch"))
    out = tmp_path / "vote"
    with pytest.raises(committee.Error, match="vote timed out.*carbon"):
        committee.exchange(CONFIG["cairn_committee"], "vote", "packet", out, 5)
    assert clock[0] == 5
    assert json.loads((out / "idle.json").read_text())["waiting"] == {"carbon": "busy"}
    assert not list(out.glob("*.request.json"))


def test_proposal_deadline_leaves_collection_time_and_requires_every_reply(monkeypatch, tmp_path):
    published = []

    def publish(repo, seat, resolution, stage, instructions, directory, deadline, until):
        assert deadline in instructions and "date -u" in instructions
        assert "one line of at most 500 characters, including when abstaining" in instructions
        assert "edits=[]" in instructions
        published.append((seat, datetime.fromisoformat(deadline), until))
        return seat

    def collect(seat, agent, until):
        if seat == "carbon":
            raise committee.Error("Missing or unhandled Cairn response")
        return {}, json.dumps(proposal(1))

    monkeypatch.setattr(committee, "resolve", lambda repo, seat, identity, until: (identity, "idle"))
    monkeypatch.setattr(committee, "check_capacity", lambda: "quota")
    monkeypatch.setattr(committee, "publish", publish)
    monkeypatch.setattr(committee, "collect", collect)
    monkeypatch.setattr(committee, "time", SimpleNamespace(monotonic=lambda: 0))
    monkeypatch.setattr(committee.worker, "_rust_source", lambda _: SOURCE)
    start = datetime.now(committee.timezone.utc)
    with pytest.raises(committee.Error, match="Missing or unhandled"):
        committee.propose(None, CONFIG, {"case": {"passes": False}}, [], tmp_path)
    assert not json.loads((tmp_path / "selection.json").read_text()).get("response_received")
    end = datetime.now(committee.timezone.utc)
    assert [s for s, _, _ in published] == SEATS
    for _, deadline, until in published:
        assert until == 600
        assert (deadline - end).total_seconds() <= 590 <= (deadline - start).total_seconds()
    assert not (tmp_path / "vote").exists()


@pytest.mark.parametrize("numbers", [(1, 2, 3), (1, 1, 3), (0, 2, 0), (0, 0, 0)])
def test_blind_ballot_returns_exact_diff_or_all_abstain(monkeypatch, tmp_path, numbers):
    monkeypatch.setattr(committee.worker, "_rust_source", lambda _: SOURCE)
    stages = []

    def exchange(roster, stage, packet, directory, until):
        assert "development_case" in packet and str(tmp_path) not in packet and "/collection" not in packet
        stages.append(stage)
        if stage == "propose":
            return dict(zip(SEATS, map(proposal, numbers)))
        candidates, _ = json.JSONDecoder().raw_decode(packet.split("\n", 1)[1])
        assert len(candidates) == len(set(numbers) - {0})
        assert all(set(row) == {"hypothesis", "patch"} for row in candidates.values())
        ranks = list(candidates)
        choice = next(k for k, row in candidates.items() if row["hypothesis"] == f"Change search {max(numbers)}")
        ranks.remove(choice)
        return ballots(*([[choice, *ranks]] * 3))

    monkeypatch.setattr(committee, "exchange", exchange)
    patch = committee.propose(None, CONFIG, {"development_case": {"passes": False}}, [], tmp_path)
    audit = json.loads((tmp_path / "selection.json").read_text())
    if any(numbers):
        assert stages == ["propose", "vote"]
        expected, hypothesis = committee.worker._parse_response(json.dumps(proposal(max(numbers))), SOURCE)
        assert patch == expected
        assert audit["candidates"][audit["winner"]] == committee.sha(expected)
        assert json.loads((tmp_path / "hypothesis.json").read_text())["hypothesis"] == hypothesis
    else:
        assert stages == ["propose"] and patch is None and not audit["candidates"]


@pytest.mark.parametrize("change", ["model", "execution", "offline", "ambiguous"])
def test_resolve_refuses_stale_or_different_member(monkeypatch, change):
    meta = dict(harness="codex", observed_model="gpt-6.3-astra", delivery_mode="existing-session", state="idle")
    row = dict(metadata=meta, online=change != "offline")
    resolved = dict(MEMBERS["astra"])
    if change == "model":
        meta.update(observed_model="other")
    if change == "execution":
        resolved.update(execution_id="two")
    data = dict(state="ambiguous" if change == "ambiguous" else "unique", candidates=[row], resolution=resolved)
    monkeypatch.setattr(committee, "cairn", lambda *args, **kwargs: data)
    with pytest.raises(committee.Error):
        committee.resolve("/collection", "astra", MEMBERS["astra"], 0)


@pytest.mark.parametrize("change", ["pending", "ack", "expired", "different_author", "version", "digest", "ok"])
def test_only_exact_authenticated_result_satisfies_request(monkeypatch, change):
    agent = "agent/astra"
    member = dict(consumer=agent, delivery_state="handled", responded=True, payload_available=True,
                  ref=dict(record_id="source", version=1))
    group = dict(event_id="request", members=[member], code="all_responded", state="collected")
    item = dict(body="{}", observed_writer=agent, version=1, body_sha256=committee.sha("{}"))
    if change == "pending":
        group.update(state="open")
    if change == "ack":
        member.update(responded=False)
    if change == "expired":
        group.update(state="incomplete")
    if change == "different_author":
        item.update(observed_writer="agent/other")
    if change == "version":
        item.update(version=2)
    if change == "digest":
        item.update(body='{"ranking":[]}')
    def fake(*args, **kwargs):
        if args == ("response-group", "request"):
            return group
        assert args == ("agent", "history") and json.loads(kwargs["body"]) == member["ref"]
        return dict(record_id="source", versions=[item])

    monkeypatch.setattr(committee, "cairn", fake)
    if change in ("pending", "ok"):
        result = committee.collect("request", "astra", 0)
        assert result == (None if change == "pending" else (member, "{}"))
    else:
        with pytest.raises(committee.Error):
            committee.collect("request", "astra", 0)
