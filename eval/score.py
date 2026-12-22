#!/usr/bin/env python3
"""Score blind CPC classification runs against the EPO's classifications.

Usage: python3 eval/score.py eval/cpc_blind_set.json RUN.json [RUN2.json ...]

RUN.json maps each test item id to the CPC symbols a classifier proposed, best first:
    {"EP4295842A1": ["A61K9/2054", "A61K31/4439"], ...}

For each run it prints, per item and in total:
  found     real codes proposed exactly
  same-mg   real codes not proposed exactly, but with a proposed code in the same main group
            (e.g. G06F11/1641 proposed for G06F11/1629): the right area, a different subgroup
  main      main codes found exactly, out of the main codes (not 2000-series or Y-section
            indexing codes)
  wrong     proposed codes that are not real codes
  precision found / proposed
"""
import json
import sys


def main_group(symbol: str) -> str:
    """'G06F11/1629' -> 'G06F11'."""
    return symbol.split("/")[0]


def score(item: dict, proposed: list[str]) -> dict:
    real = [c["symbol"] for c in item["cpc"]]
    main = {c["symbol"] for c in item["cpc"] if c.get("kind") == "main"}
    # Normalised and de-duplicated (first occurrence kept): a code proposed twice is one proposal.
    proposed = list(dict.fromkeys(p.strip().upper().replace(" ", "") for p in proposed))
    found = [r for r in real if r in proposed]
    same_mg = [r for r in real if r not in proposed and any(main_group(p) == main_group(r) for p in proposed)]
    return {
        "real": len(real),
        "found": len(found),
        "same_mg": len(same_mg),
        "main_real": len(main),
        "main_found": len(main & set(found)),
        "proposed": len(proposed),
        "wrong": len([p for p in proposed if p not in real]),
    }


def main() -> None:
    items = json.load(open(sys.argv[1]))
    for run_path in sys.argv[2:]:
        run = json.load(open(run_path))
        print(f"== {run_path}")
        print(f"{'item':16} {'found':>9} {'same-mg':>8} {'main':>7} {'wrong':>6} {'precision':>9}")
        total = dict.fromkeys(["real", "found", "same_mg", "main_real", "main_found", "proposed", "wrong"], 0)
        for item in items:
            s = score(item, run.get(item["id"], []))
            for k in total:
                total[k] += s[k]
            prec = f"{s['found'] / s['proposed']:.0%}" if s["proposed"] else "-"
            print(f"{item['id']:16} {s['found']:>4}/{s['real']:<4} {s['same_mg']:>8} {s['main_found']:>3}/{s['main_real']:<3} {s['wrong']:>6} {prec:>9}")
        prec = f"{total['found'] / total['proposed']:.0%}" if total["proposed"] else "-"
        print(f"{'TOTAL':16} {total['found']:>4}/{total['real']:<4} {total['same_mg']:>8} "
              f"{total['main_found']:>3}/{total['main_real']:<3} {total['wrong']:>6} {prec:>9}")
        print(f"recall {total['found'] / total['real']:.0%}, with same main group "
              f"{(total['found'] + total['same_mg']) / total['real']:.0%}, main codes "
              f"{total['main_found'] / max(total['main_real'], 1):.0%}\n")


if __name__ == "__main__":
    main()
