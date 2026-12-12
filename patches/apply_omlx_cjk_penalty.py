#!/usr/bin/env python3
"""Idempotent patcher that hooks CJK soft logit penalty (Δ=-5.0 after </think>) into oMLX."""
import shutil
import sys
from pathlib import Path

OMLX_PKG = Path("/opt/homebrew/opt/omlx/libexec/lib/python3.11/site-packages/omlx")
MODULE_BACKUP = Path(__file__).parent / "omlx_cjk_soft_penalty.py"
MODULE_DEST = OMLX_PKG / "cjk_soft_penalty.py"
SCHEDULER = OMLX_PKG / "scheduler.py"

MARKER = "# [PATCH:CJKSoftPenalty]"

def main() -> int:
    if not SCHEDULER.exists():
        print(f"ERROR: {SCHEDULER} not found", file=sys.stderr)
        return 1

    # Keep backup copy of module inside repo/patches for future brew upgrades
    if MODULE_DEST.exists() and not MODULE_BACKUP.exists():
        shutil.copy2(MODULE_DEST, MODULE_BACKUP)
    elif MODULE_BACKUP.exists():
        shutil.copy2(MODULE_BACKUP, MODULE_DEST)

    src = SCHEDULER.read_text(encoding="utf-8")
    if MARKER in src:
        print("OK: scheduler.py already patched with CJKSoftPenalty.")
        return 0

    bak = SCHEDULER.with_suffix(".py.bak-pre-cjk")
    if not bak.exists():
        shutil.copy2(SCHEDULER, bak)

    # 1. Init hook right after _model_suppress_tokens
    init_target = "        self._model_suppress_tokens: set[int] = self._load_model_suppress_tokens()"
    init_repl = (
        init_target
        + "\n        "
        + MARKER
        + "\n        from .cjk_soft_penalty import build_cjk_penalty_state\n"
        + "        self._cjk_penalty_state = build_cjk_penalty_state(self.tokenizer)"
    )
    assert src.count(init_target) == 1, f"Expected 1 init_target, got {src.count(init_target)}"
    src = src.replace(init_target, init_repl, 1)

    # 2. Both logits_processors hooks right after suppress_processor append
    lp_target = (
        "        if suppress_processor is not None:\n"
        "            logits_processors.append(suppress_processor)"
    )
    lp_repl = (
        lp_target
        + "\n        "
        + MARKER
        + "\n        from .cjk_soft_penalty import make_cjk_soft_penalty_processor\n"
        + "        cjk_processor = make_cjk_soft_penalty_processor(getattr(self, '_cjk_penalty_state', None))\n"
        + "        if cjk_processor is not None:\n"
        + "            logits_processors.append(cjk_processor)"
    )
    count = src.count(lp_target)
    assert count >= 1, "Could not find suppress_processor hook in scheduler.py"
    src = src.replace(lp_target, lp_repl)

    SCHEDULER.write_text(src, encoding="utf-8")
    print(f"OK: Patched {SCHEDULER} (init + {count} logits_processors hooks). Backup: {bak}")
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
