"""Check the deployable single-region scrape config, rules and Grafana queries."""
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    tool = os.environ.get("PROMTOOL_BIN", "promtool")
    deploy = Path(__file__).resolve().parents[2] / "deploy"
    rules = deploy / "prometheus"
    subprocess.run([tool, "check", "config", rules/"regional-raft.example.yml"], check=True)
    subprocess.run([tool, "test", "rules", rules/"regional-raft.test.yml"], check=True)
    dashboard = json.loads((deploy/"grafana/regional-raft.json").read_text())
    samples = []

    def sample(name, labels, values):
        samples.append(dict(series=name+"{"+labels+"}", values=values))

    voter = 'job="privchat-raft",cluster="c",region="r",instance="v",node="1"'
    coordinator = 'job="privchat-coordinator",cluster="c",region="r",instance="m"'
    group = voter + ',group="0"'
    sample("up", coordinator, "1x8")
    sample("privchat_connection_online_sessions", coordinator, "12x8")
    sample("up", voter, "1x8")
    sample("privchat_raft_sample_timestamp_seconds", voter, "0+15x8")
    for name, value in dict(leader_id=1, committed_index=32, applied_index=30, pending_entries=5,
                            stall_seconds=8, disk_free_bytes=1024, disk_probe_ok=1,
                            hot_page_retained_bytes=2048, hot_page_limit_bytes=4096,
                            wal_index_charged_bytes=100, wal_index_admission_bytes=400).items():
        sample("privchat_raft_"+name, group, str(value)+"x8")
    sample("privchat_raft_transport_refusals_total", group+',direction="send"', "0+15x8")
    sample("privchat_raft_transport_available_bytes", voter+',direction="send",lane="log"', "512x8")
    for key, delta in dict(proposal_completed_total=300, proposal_slow_total=90,
                           proposal_regular_completed_total=100, proposal_regular_slow_total=10,
                           headroom_rejections_total=15, hot_page_pinned_bypasses_total=45).items():
        sample("privchat_raft_"+key, group, f"0+{delta}x8")
    expected = {1: 12, 2: 0, 3: 1, 4: 2, 5: 5, 6: 8, 7: 1024, 8: .25, 9: 1, 10: 512,
                11: .1, 12: 1, 13: .5, 14: 3}
    checks = []
    for panel in dashboard["panels"]:
        target, = panel["targets"]
        expr = target["expr"].replace("$cluster", "c").replace("$region", "r")
        checks.append(dict(expr=f"sum({expr})", eval_time="2m",
                           exp_samples=[dict(labels="{}", value=expected.pop(panel["id"]))]))
    if expected:
        raise ValueError(f"missing panels {list(expected)}")
    suite = dict(fuzzy_compare=True, rule_files=[str(rules/"regional-raft.rules.yml")], evaluation_interval="15s",
                 tests=[dict(interval="15s", input_series=samples, promql_expr_test=checks)])
    with tempfile.TemporaryDirectory() as directory:
        test = Path(directory)/"dashboard.yml"
        test.write_text(json.dumps(suite))
        subprocess.run([tool, "test", "rules", test], check=True)


if __name__ == "__main__":
    main()
