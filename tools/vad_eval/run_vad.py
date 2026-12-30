# Silero VAD 评估：对 packs 原包量静音段，验证自动切头尾/找有效段的可行性和速度
import numpy as np, soundfile as sf, onnxruntime as ort, pathlib, time, json

sess = ort.InferenceSession("tools/vad_eval/silero_vad.onnx", providers=["CPUExecutionProvider"])
print("inputs:", [(i.name, [d for d in i.shape]) for i in sess.get_inputs()])
print("outputs:", [o.name for o in sess.get_outputs()])

def vad_segments(path):
    data, sr = sf.read(str(path))
    if data.ndim > 1: data = data.mean(axis=1)
    x = data.astype(np.float32)
    if sr != 16000:
        # 简单线性重采样仅供评估速度口径（精确由 onnxruntime 侧的 resampler 决定，长音频先粗测）
        n = int(len(x) * 16000 / sr)
        x = np.interp(np.linspace(0, len(x)-1, n), np.arange(len(x)), x).astype(np.float32)
        sr = 16000
    state = np.zeros((2,1,128), dtype=np.float32); ctx = np.zeros((1,64), dtype=np.float32)
    probs = []
    step = 512
    t0 = time.time()
    # Silero ONNX 标准用法：每帧 512 样本(32ms)，input [1,512] 或 [1,576](带64上下文)
    frame = np.concatenate([ctx[0], x[:576]], axis=0) if len(x) >= 576 else None
    if frame is None: return [], 0.0
    # 用 576 窗滑动：首帧 ctx=0
    pos = 0
    first = True
    total = len(x)
    while pos + 512 <= total:
        if first:
            window = np.concatenate([np.zeros(64, dtype=np.float32), x[:512]])
            first = False
        else:
            window = np.concatenate([x[pos-64:pos], x[pos:pos+512]])
        inp = window[None, :]
        out = sess.run(None, {"input": inp, "state": state, "sr": np.array(16000, dtype=np.int64)})
        prob = float(out[0][0][0]); state = out[1]
        probs.append(prob)
        pos += step
    dt = time.time() - t0
    probs = np.array(probs)
    # 帧率 31.25/s，段落合并 (prob>0.5)
    segs = []; in_seg = False; start = 0
    for i, p in enumerate(probs):
        if p > 0.5 and not in_seg: start = i; in_seg = True
        if (p <= 0.5 or i == len(probs)-1) and in_seg:
            segs.append((round(start*512/sr,2), round(((i if p<=0.5 else i+1)*512)/sr,2)))
            in_seg = False
    return segs, dt, probs

results = []
for p in sorted(pathlib.Path("packs").glob("*.wav")):
    if any(t in p.name for t in ("_纯人声","_去回响")): continue
    segs, dt, probs = vad_segments(p)
    head = segs[0][0] if segs else None
    tail = segs[-1][1] if segs else None
    info = sf.info(str(p))
    print(f"{p.name} dur={info.duration:.1f}s infer={dt:.2f}s segs={len(segs)} head_silence={head} tail_silence={(info.duration-tail) if tail else None} first={segs[:2]}")
    results.append({"file": p.name, "duration_s": round(info.duration,2), "infer_s": round(dt,2), "segments": segs})
pathlib.Path("tools/vad_eval/results.json").write_text(json.dumps(results, ensure_ascii=False, indent=1), encoding="utf-8")
