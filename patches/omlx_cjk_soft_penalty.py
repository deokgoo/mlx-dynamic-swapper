"""GPU-native post-</think> CJK (Hanzi/Kana) soft logit penalty for oMLX.

Applies a configurable soft penalty (default delta = -5.0) to CJK/Kana tokens
ONLY after the closing </think> token (or immediately when thinking is disabled),
leaving internal <think> reasoning and English/code tokens 100% untouched.

Environment variables:
  OMLX_CJK_SOFT_PENALTY: float penalty delta (default "-5.0"; "0" or "off" disables)
  OMLX_CJK_PENALTY_MODE: "multi" (2+ consecutive Hanzi only, kana untouched, default)
                     or "all" (every Hanzi + Kana token; NOT safe for Japanese)
"""

from __future__ import annotations

import logging
import os
import re
from dataclasses import dataclass
from typing import Any, Optional

logger = logging.getLogger(__name__)

_PAT_ALL = re.compile(r"[\u4e00-\u9fff\u3400-\u4dbf\u3040-\u309f\u30a0-\u30ff]")
# 'multi': penalize only runs of 2+ consecutive Hanzi. Kana tokens are NEVER
# masked — Japanese kana and single-kanji words (e.g. 来 + kana) must survive.
# Stray-Hanzi detection in Korean output relies on multi-Hanzi words
# (物流, 混在), which is what actually leaks into Korean text.
_PAT_MULTI = re.compile(r"[\u4e00-\u9fff\u3400-\u4dbf]{2,}")


@dataclass
class CjkPenaltyState:
    bias_fp32: Any  # mx.array shape (vocab_size,)
    bias_cache: dict[Any, Any]  # dtype -> mx.array
    vocab_size: int
    masked_count: int
    delta: float
    mode: str
    think_start_id: Optional[int]
    think_end_id: Optional[int]

    def get_bias(self, dtype: Any) -> Any:
        cached = self.bias_cache.get(dtype)
        if cached is None:
            cached = self.bias_fp32.astype(dtype)
            self.bias_cache[dtype] = cached
        return cached


def _parse_delta() -> float:
    raw = os.environ.get("OMLX_CJK_SOFT_PENALTY", "-5.0").strip().lower()
    if raw in ("", "0", "0.0", "off", "false", "none"):
        return 0.0
    try:
        val = float(raw)
        return -abs(val) if val != 0.0 else 0.0
    except ValueError:
        logger.warning("Invalid OMLX_CJK_SOFT_PENALTY=%r; using -5.0", raw)
        return -5.0


def _encode_single_id(tok: Any, text: str) -> Optional[int]:
    try:
        if hasattr(tok, "convert_tokens_to_ids"):
            tid = tok.convert_tokens_to_ids(text)
            if isinstance(tid, int) and tid >= 0:
                return tid
    except Exception:
        pass
    try:
        ids = tok.encode(text, add_special_tokens=False)
        if ids and len(ids) == 1:
            return int(ids[0])
    except Exception:
        pass
    return None


def build_cjk_penalty_state(tokenizer: Any) -> Optional[CjkPenaltyState]:
    """Precompute 1D GPU logit bias vector once at model load."""
    delta = _parse_delta()
    if delta == 0.0:
        logger.info("CJK soft penalty disabled via OMLX_CJK_SOFT_PENALTY")
        return None

    mode = os.environ.get("OMLX_CJK_PENALTY_MODE", "all").strip().lower()
    if mode not in ("all", "multi"):
        mode = "all"
    pattern = _PAT_ALL if mode == "all" else _PAT_MULTI

    inner = getattr(tokenizer, "_tokenizer", tokenizer)
    try:
        vocab = inner.get_vocab() if hasattr(inner, "get_vocab") else None
    except Exception:
        vocab = None

    if not vocab or not isinstance(vocab, dict):
        logger.debug("CJK soft penalty skipped: tokenizer has no get_vocab()")
        return None

    vocab_size = max(max(vocab.values()) + 1, len(vocab))
    if hasattr(inner, "vocab_size") and isinstance(inner.vocab_size, int):
        vocab_size = max(vocab_size, inner.vocab_size)

    import mlx.core as mx
    import numpy as np

    bias_np = np.zeros(vocab_size, dtype=np.float32)
    masked_count = 0
    decode_fn = getattr(inner, "decode", None)
    if decode_fn is None:
        return None

    for _, tid in vocab.items():
        if not isinstance(tid, int) or tid < 0 or tid >= vocab_size:
            continue
        try:
            piece = decode_fn([tid], skip_special_tokens=False)
        except TypeError:
            try:
                piece = decode_fn([tid])
            except Exception:
                continue
        except Exception:
            continue
        if piece and pattern.search(piece):
            bias_np[tid] = delta
            masked_count += 1

    if masked_count == 0:
        return None

    bias_fp32 = mx.array(bias_np)
    mx.eval(bias_fp32)

    think_start_id = _encode_single_id(inner, "<think>")
    think_end_id = _encode_single_id(inner, "</think>")

    logger.info(
        "CJKSoftPenalty enabled (delta=%.1f, mode=%s, masked=%d/%d tokens, <think>=%s, </think>=%s)",
        delta,
        mode,
        masked_count,
        vocab_size,
        think_start_id,
        think_end_id,
    )
    return CjkPenaltyState(
        bias_fp32=bias_fp32,
        bias_cache={mx.float32: bias_fp32},
        vocab_size=vocab_size,
        masked_count=masked_count,
        delta=delta,
        mode=mode,
        think_start_id=think_start_id,
        think_end_id=think_end_id,
    )


class CjkSoftPenaltyProcessor:
    """Per-request logits processor applying CJK soft penalty after </think>.

    Follows oMLX's ThinkingBudgetProcessor protocol (snapshot_state /
    restore_state + _HostTokens-safe incremental token reading) so Lightning
    MTP never stalls or parks.
    """

    def __init__(self, state: CjkPenaltyState, start_in_thinking: bool = False):
        self._state = state
        self._in_thinking: bool = start_in_thinking
        self._accepted_up_to: Optional[int] = None

    def snapshot_state(self) -> tuple[bool, Optional[int]]:
        return (self._in_thinking, self._accepted_up_to)

    def restore_state(self, snap: tuple[bool, Optional[int]]) -> None:
        self._in_thinking, self._accepted_up_to = snap

    def _detect_prompt_thinking(self, tokens: Any, n: int) -> bool:
        t_start = self._state.think_start_id
        t_end = self._state.think_end_id
        if t_start is None or t_end is None or n == 0:
            return False
        # Safe with both list/mx.array and oMLX _HostTokens (which raises IndexError < _base)
        base = getattr(tokens, "_base", 0)
        scan_start = max(base, n - 16)
        for i in range(n - 1, scan_start - 1, -1):
            try:
                tid = int(tokens[i])
            except IndexError:
                break
            if tid == t_end:
                return False
            if tid == t_start:
                return True
        return self._in_thinking

    def __call__(self, tokens: Any, logits: Any) -> Any:
        n = len(tokens)
        if self._accepted_up_to is None:
            self._in_thinking = self._detect_prompt_thinking(tokens, n)
            self._accepted_up_to = n
        elif n > self._accepted_up_to:
            t_start = self._state.think_start_id
            t_end = self._state.think_end_id
            base = getattr(tokens, "_base", 0)
            start_i = max(self._accepted_up_to, base)
            for i in range(start_i, n):
                tid = int(tokens[i])
                if t_end is not None and tid == t_end:
                    self._in_thinking = False
                elif t_start is not None and tid == t_start:
                    self._in_thinking = True
            self._accepted_up_to = n

        if logits is None or self._in_thinking:
            return logits

        if logits.shape[-1] == self._state.vocab_size:
            return logits + self._state.get_bias(logits.dtype)
        return logits


def make_cjk_soft_penalty_processor(
    state: Optional[CjkPenaltyState],
    start_in_thinking: bool = False,
) -> Optional[CjkSoftPenaltyProcessor]:
    if state is None:
        return None
    return CjkSoftPenaltyProcessor(state, start_in_thinking=start_in_thinking)
