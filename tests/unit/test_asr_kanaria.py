import json

import numpy as np
import pytest

from host import asr_kanaria as k
from host.render import DEICTIC, NOT_POINTING
from host.transcribe import transcribe

SPEC = {
    "blank_id": 0, "decoder_initial_context": [-1, 0], "encoder_frame_shift_ms": 40,
    "preprocessing": {"sample_rate_hz": 16000, "num_mel_bins": 80, "frame_length_ms": 25, "frame_shift_ms": 10,
                      "preemphasis_coefficient": 0.97, "low_freq_hz": 20, "high_freq_hz": 7600},
}


def chars(text, step=120):
    return [(ch, index * step, 0.9) for index, ch in enumerate(text)]


def test_group_words_keeps_pointing_words_whole():
    words = k.group_words(chars("ここがおかしいこのようにこれ"), DEICTIC + NOT_POINTING)
    texts = [word["text"] for word in words]
    assert texts[0] == "ここ" and words[0]["start"] == 0
    assert "このように" in texts  # 指していない言い方は丸ごと 1 語にして、render が除けるようにする
    assert texts[-1] == "これ"


def test_group_words_joins_latin_runs_and_splits_on_spaces():
    tokens = [("▁U", 0, 0.9), ("I", 40, 0.8), ("▁U", 80, 0.9), ("X", 120, 0.7), ("の", 160, 0.9)]
    words = k.group_words(tokens, DEICTIC)
    assert [word["text"] for word in words] == [" UI", " UX", "の"]
    assert words[1]["probability"] == 0.7


def test_fbank_frame_count_follows_kaldi_without_snipped_edges():
    banks = k.mel_banks(SPEC)
    assert banks.shape == (80, 257) and not banks[:, 256].any()
    samples = np.random.default_rng(1).uniform(-0.1, 0.1, 16000).astype(np.float32)
    assert k.fbank(samples, SPEC, banks).shape == (100, 80)
    assert k.fbank(samples[:50], SPEC, banks).shape == (0, 80)


def test_fbank_matches_torchaudio_kaldi():
    kaldi = pytest.importorskip("torchaudio.compliance.kaldi")
    torch = pytest.importorskip("torch")
    samples = (0.3 * np.sin(np.arange(24000) * 0.05)
               + np.random.default_rng(2).normal(0, 0.02, 24000)).astype(np.float32)
    ours = k.fbank(samples, SPEC, k.mel_banks(SPEC))
    reference = kaldi.fbank(torch.from_numpy(samples)[None], sample_frequency=16000, frame_length=25, frame_shift=10,
                            dither=0.0, preemphasis_coefficient=0.97, remove_dc_offset=True, window_type="povey",
                            round_to_power_of_two=True, snip_edges=False, num_mel_bins=80, low_freq=20,
                            high_freq=7600, use_energy=False, use_log_fbank=True, use_power=True).numpy()
    assert ours.shape == reference.shape
    assert np.abs(ours - reference).max() < 1e-3


class FakeSession:
    def __init__(self, function):
        self.function = function

    def run(self, _names, feeds):
        return self.function(feeds)


def fake_model(script):
    """script[t] = その枠で文脈の最後のトークンが c のときに出すトークン (無ければ空白)。"""
    model = k.Kanaria.__new__(k.Kanaria)
    model.spec, model.blank, model.frame_ms = SPEC, 0, 40
    model.banks = k.mel_banks(SPEC)
    model.tokens = {0: "<blk>", 1: "こ", 2: "れ", 3: "。"}
    frames = len(script)
    model.encoder = FakeSession(lambda feeds: [np.arange(frames, dtype=np.float32)[None, :, None].repeat(512, 2),
                                               np.array([frames])])
    model.decoder = FakeSession(lambda feeds: [np.full((1, 512), float(feeds["y"][0, 1]), dtype=np.float32)])

    def joiner(feeds):
        out = np.zeros((len(feeds["encoder_out"]), 4), dtype=np.float32)
        for row, (frame, last) in enumerate(zip(feeds["encoder_out"][:, 0], feeds["decoder_out"][:, 0])):
            token = script[int(frame)].get(int(last), 0)
            out[row, token] = 5.0
        return [out]

    model.joiner = FakeSession(joiner)
    return model


def test_decode_in_blocks_matches_one_frame_at_a_time():
    # 枠 3 で「こ」、枠 20 (16 枠のまとめの境目の後) で「れ」、枠 21 で「。」。文脈が違えば出さない。
    script = [{} for _ in range(40)]
    script[3] = {0: 1}
    script[20] = {1: 2}
    script[21] = {2: 3}
    script[30] = {0: 1}  # 文脈が「。」なので出ない
    model = fake_model(script)
    found = model.decode(np.zeros(16000 * 2, dtype=np.float32))
    assert [(text, ms) for text, ms, _ in found] == [("こ", 120), ("れ", 800), ("。", 840)]
    assert all(0 < probability <= 1 for _, _, probability in found)


def test_missing_model_tells_how_to_download(tmp_path, monkeypatch):
    monkeypatch.setenv("HF_HUB_CACHE", str(tmp_path))
    with pytest.raises(FileNotFoundError, match="hf download Parakeet-Inc/kanaria --revision v1.0"):
        k.local_model()
    repo = tmp_path / "models--Parakeet-Inc--kanaria"
    (repo / "refs").mkdir(parents=True)
    (repo / "refs" / "v1.0").write_text("a" * 40, encoding="utf-8")
    (repo / "snapshots" / ("a" * 40) / "onnx" / "v1_0").mkdir(parents=True)
    with pytest.raises(FileNotFoundError, match="encoder.q8.onnx"):
        k.local_model()


def test_unknown_engine_is_refused():
    with pytest.raises(ValueError, match="kanaria か whisper"):
        transcribe(b"", 0, engine="other")


def test_model_json_settings_match_what_fbank_assumes():
    try:
        model_dir = k.local_model()
    except FileNotFoundError:
        pytest.skip("Kanaria のモデルが手元に無い")
    spec = json.loads((model_dir / "model.json").read_text(encoding="utf-8"))
    pre = spec["preprocessing"]
    assert (pre["type"], pre["window_type"], pre["dither"], pre["snip_edges"]) == ("kaldi_fbank", "povey", 0, False)
    assert spec["max_symbols_per_frame"] == 1 and spec["model_type"] == "rnnt"
