#!/usr/bin/env python3
import argparse
import json
import shlex
import subprocess
import sys
from collections import defaultdict


TEST_PACKAGES = {"leodos-spacecomp", "leodos-protocols", "router"}
REPORT_PACKAGES = {"leodos-spacecomp", "leodos-protocols", "leodos-libcfs", "router"}

SPACE_COMP_PREFIX = "crates/leodos-spacecomp/src/"
INCLUDED_PREFIXES = {
    SPACE_COMP_PREFIX,
    "apps/router_udp/fsw/src/",
    "crates/leodos-protocols/src/network/isl/routing/",
}

INCLUDED_FILES = {
    "crates/leodos-protocols/src/buffer_pool.rs",
    "crates/leodos-protocols/src/datalink/framing/mod.rs",
    "crates/leodos-protocols/src/datalink/framing/sdlp/aos.rs",
    "crates/leodos-protocols/src/datalink/framing/sdlp/mod.rs",
    "crates/leodos-protocols/src/datalink/framing/sdlp/tc.rs",
    "crates/leodos-protocols/src/datalink/framing/sdlp/tm.rs",
    "crates/leodos-protocols/src/datalink/link/cfs/sb.rs",
    "crates/leodos-protocols/src/datalink/link/cfs/udp.rs",
    "crates/leodos-protocols/src/datalink/link/framed.rs",
    "crates/leodos-protocols/src/datalink/link/tc.rs",
    "crates/leodos-protocols/src/datalink/link/tm.rs",
    "crates/leodos-protocols/src/datalink/security/mod.rs",
    "crates/leodos-protocols/src/datalink/security/sdls/gcm.rs",
    "crates/leodos-protocols/src/datalink/security/sdls/key.rs",
    "crates/leodos-protocols/src/datalink/security/sdls/mod.rs",
    "crates/leodos-protocols/src/datalink/security/sdls/security_header.rs",
    "crates/leodos-protocols/src/datalink/spp/mod.rs",
    "crates/leodos-protocols/src/network/isl/address.rs",
    "crates/leodos-protocols/src/network/isl/aoi.rs",
    "crates/leodos-protocols/src/network/isl/geo.rs",
    "crates/leodos-protocols/src/network/isl/projection.rs",
    "crates/leodos-protocols/src/network/isl/shell.rs",
    "crates/leodos-protocols/src/network/isl/torus.rs",
    "crates/leodos-protocols/src/network/ptp.rs",
    "crates/leodos-protocols/src/transport/srspp/api/cfs/clock.rs",
    "crates/leodos-protocols/src/transport/srspp/api/cfs/endpoint.rs",
    "crates/leodos-protocols/src/transport/srspp/api/cfs/mod.rs",
    "crates/leodos-protocols/src/transport/srspp/api/cfs/receiver.rs",
    "crates/leodos-protocols/src/transport/srspp/api/cfs/sender.rs",
    "crates/leodos-protocols/src/transport/srspp/dtn.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/mod.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/reassembly/fast.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/reassembly/lite.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/reassembly/packed.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/utils/bitset.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/utils/bump_slab.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/utils/gap_tracker.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/receiver/utils/slotmap.rs",
    "crates/leodos-protocols/src/transport/srspp/machine/sender.rs",
    "crates/leodos-protocols/src/transport/srspp/packet.rs",
    "crates/leodos-protocols/src/transport/srspp/rto.rs",
    "crates/leodos-protocols/src/utils/bits.rs",
    "crates/leodos-libcfs/src/cfe/duration.rs",
    "crates/leodos-libcfs/src/cfe/es/app.rs",
    "crates/leodos-libcfs/src/cfe/es/perf.rs",
    "crates/leodos-libcfs/src/cfe/es/pool.rs",
    "crates/leodos-libcfs/src/cfe/es/system.rs",
    "crates/leodos-libcfs/src/cfe/evs/event.rs",
    "crates/leodos-libcfs/src/cfe/sb/msg.rs",
    "crates/leodos-libcfs/src/cfe/sb/pipe.rs",
    "crates/leodos-libcfs/src/cfe/sb/send_buf.rs",
    "crates/leodos-libcfs/src/cfe/tbl.rs",
    "crates/leodos-libcfs/src/cfe/time.rs",
    "crates/leodos-libcfs/src/error.rs",
    "crates/leodos-libcfs/src/log.rs",
    "crates/leodos-libcfs/src/os/fs.rs",
    "crates/leodos-libcfs/src/os/net.rs",
    "crates/leodos-libcfs/src/runtime/join.rs",
    "crates/leodos-libcfs/src/runtime/mod.rs",
    "crates/leodos-libcfs/src/runtime/reactor.rs",
    "crates/leodos-libcfs/src/runtime/scope.rs",
    "crates/leodos-libcfs/src/runtime/select_either.rs",
    "crates/leodos-libcfs/src/runtime/time.rs",
    "crates/leodos-libcfs/src/status.rs",
}


def cargo_args() -> int:
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            text=True,
        )
    )
    packages = sorted(package["name"] for package in metadata["packages"])
    args = []
    for package in packages:
        if package not in TEST_PACKAGES:
            args.extend(["--exclude-from-test", package])
    for package in packages:
        if package not in REPORT_PACKAGES:
            args.extend(["--exclude-from-report", package])
    print(" ".join(shlex.quote(arg) for arg in args))
    return 0


def normalize(filename: str) -> str:
    for marker in ("crates/", "apps/", "tools/"):
        index = filename.find(marker)
        if index != -1:
            return filename[index:]
    return filename


def is_included(filename: str) -> bool:
    return (
        any(filename.startswith(prefix) for prefix in INCLUDED_PREFIXES)
        or filename in INCLUDED_FILES
    )


def group_name(filename: str) -> str:
    if filename.startswith("crates/leodos-spacecomp/"):
        return "leodos-spacecomp"
    if filename.startswith("crates/leodos-protocols/"):
        return "selected leodos-protocols files"
    if filename.startswith("crates/leodos-libcfs/"):
        return "selected leodos-libcfs files"
    if filename.startswith("apps/router_udp/"):
        return "router app"
    return "other"


def add_metric(total: dict, metric: str, summary: dict) -> None:
    item = summary[metric]
    total[metric]["covered"] += item.get("covered", 0)
    total[metric]["count"] += item.get("count", 0)


def percent(covered: int, count: int) -> float:
    if count == 0:
        return 0.0
    return covered * 100.0 / count


def print_metric(label: str, covered: int, count: int) -> None:
    print(f"{label:10} {covered:5}/{count:<5} {percent(covered, count):6.2f}%")


def summary(path: str, show_files: bool) -> int:
    with open(path, "r", encoding="utf-8") as handle:
        report = json.load(handle)

    files = []
    for item in report["data"][0]["files"]:
        filename = normalize(item["filename"])
        if is_included(filename):
            files.append((filename, item["summary"]))

    files.sort()
    groups = defaultdict(
        lambda: {
            "lines": {"covered": 0, "count": 0},
            "functions": {"covered": 0, "count": 0},
            "branches": {"covered": 0, "count": 0},
            "regions": {"covered": 0, "count": 0},
        }
    )
    total = {
        "lines": {"covered": 0, "count": 0},
        "functions": {"covered": 0, "count": 0},
        "branches": {"covered": 0, "count": 0},
        "regions": {"covered": 0, "count": 0},
    }

    for filename, file_summary in files:
        group = groups[group_name(filename)]
        for metric in total:
            add_metric(group, metric, file_summary)
            add_metric(total, metric, file_summary)

    print("SpaceCoMP coverage summary")
    print(f"Included files in report: {len(files)}")
    print()
    for group in (
        "leodos-spacecomp",
        "selected leodos-protocols files",
        "selected leodos-libcfs files",
        "router app",
    ):
        print(group)
        for metric in ("lines", "functions", "branches"):
            item = groups[group][metric]
            print_metric(metric, item["covered"], item["count"])
        print()

    print("total")
    for metric in ("lines", "functions", "branches", "regions"):
        item = total[metric]
        print_metric(metric, item["covered"], item["count"])

    if show_files:
        print()
        print("included files")
        for filename, file_summary in files:
            lines = file_summary["lines"]
            print_metric(filename, lines["covered"], lines["count"])

    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    subcommands = parser.add_subparsers(dest="command", required=True)
    subcommands.add_parser("cargo-args")

    summary_parser = subcommands.add_parser("summary")
    summary_parser.add_argument("json_report")
    summary_parser.add_argument("--show-files", action="store_true")

    args = parser.parse_args()
    if args.command == "cargo-args":
        return cargo_args()
    if args.command == "summary":
        return summary(args.json_report, args.show_files)
    return 1


if __name__ == "__main__":
    sys.exit(main())
