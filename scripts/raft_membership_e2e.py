"""Build a disposable SDK example without editing the SDK's tracked files."""
from pathlib import Path
import argparse
import json
import shutil
import subprocess
import sys
import tempfile

root = Path(__file__).resolve().parents[1]
parser=argparse.ArgumentParser()
mode=parser.add_mutually_exclusive_group()
mode.add_argument("--projector-exit",action="store_true")
mode.add_argument("--snapshot-loss",action="store_true")
mode.add_argument("--partition",action="store_true")
flags=[]
args=parser.parse_args()
if args.partition or args.snapshot_loss or args.projector_exit:
    artifacts=subprocess.check_output(["cargo","test","--locked","-p","privchat-raft-tests","--test","regional",
        "--no-run","--message-format=json-render-diagnostics"],cwd=root,text=True)
    nodes=[row["executable"] for row in map(json.loads,artifacts.splitlines())
           if row.get("executable") and row["target"]["name"]=="regional" and row["profile"]["test"]]
    assert len(nodes)==1,nodes
    flags=["--partition-fixture",nodes[0]]
    if args.projector_exit:
        subprocess.run([sys.executable,"scripts/gate_msg_e2e.py","multi","--raft-groups","2",
                        "--projector-exit","--phases","phase1,phase2,phase3",*flags],cwd=root,check=True)
        raise SystemExit(0)
    if args.snapshot_loss:
        subprocess.run([sys.executable,"scripts/gate_msg_e2e.py","multi","--raft-groups","2",
                        "--replace-leader","--phases","phase1,phase2,phase3","--drop-first-snapshot",*flags],
                       cwd=root,check=True)
        raise SystemExit(0)
sdk = root.parent / "privchat-sdk"
examples = sdk / "crates/privchat-sdk/examples"
with tempfile.TemporaryDirectory(dir=examples, prefix="regional_membership_") as directory:
    client = Path(directory)
    for name in ("account_manager.rs", "types.rs", "refresh_host.rs"):
        shutil.copyfile(examples / "accounts" / name, client / name)
    for name in ("raft_wal.py", "raft_mute_audit.py"):
        shutil.copyfile(root / "scripts" / name, client / name)
    shutil.copyfile(root / "scripts/raft_membership_client.rs", client / "main.rs")
    subprocess.run(["cargo", "build", "--locked", "-p", "privchat-sdk", "--example", client.name],
                   cwd=sdk, check=True)
    executable = sdk / "target/debug/examples" / client.name
    try:
        subprocess.run([sys.executable, "scripts/gate_msg_e2e.py", "multi", "--raft-groups", "2",
                        "--membership-client", str(executable),*flags], cwd=root, check=True)
    finally:
        executable.unlink(missing_ok=True)
        executable.with_suffix(".d").unlink(missing_ok=True)
