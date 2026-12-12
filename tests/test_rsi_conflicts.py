from lab import rsi_conflicts as study


def test_neighborhood_uses_untuned_distance_and_unambiguous_filters():
    nets = [{"id": i, "name": n} for i, n in enumerate(["", "P", "SIG", "NEAR", "*", "/X", "X"])]
    pads = [{"id": str(i), "net": i, "at": [x, 0]} for i, x in enumerate([0, 0, 9, 1, 0, 7, 0])]
    report = {"unconnected_items": [{"items": [{"uuid": "1", "pos": {"x": 0, "y": 0}}]}]}
    for order in [pads, pads[::-1]]:
        req = {"nets": nets, "pads": order}
        assert study.neighborhood(req, report, 2) == ["P", "NEAR"]
        assert study.neighborhood(req, report, 8) == ["P", "NEAR", "/X", "SIG"]
        assert not study.neighborhood(req, {"unconnected_items": []}, 4)


def test_scope_mismatch_and_incomplete_results_are_not_ties():
    result = dict(request_sha256="a", nets=["P", "SIG"], geometry_ok=True, introduced_errors=0, opens=3)
    assert study.change(result, result) == "tie"
    for key in ("request_sha256", "nets"):
        assert study.change(result, dict(result, **{key: None})) == "mismatch"
    assert study.change(result, dict(result, opens=None)) == "ungraded"
    assert study.change(result, dict(result, opens=2)) == "gain"
    assert study.change(result, dict(result, opens=2, introduced_errors=1)) == "loss"
