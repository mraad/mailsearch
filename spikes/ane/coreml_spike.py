"""Neural Engine spike, option 3: convert bge-small to one fp16 Core ML ML Program and time
CPU_ONLY vs CPU_AND_NE vs ALL on the same mail texts (fixed batch x seq shapes).

uv run --python 3.12 --with "coremltools>=8.3" --with "torch==2.7.0" --with "transformers<4.50" --with "numpy<2.3" spikes/ane/coreml_spike.py [N] [seq] [batch]
"""

import os
import sqlite3
import sys
import time

import coremltools as ct
import numpy as np
import torch
from transformers import AutoModel, AutoTokenizer

N = int(sys.argv[1]) if len(sys.argv) > 1 else 512
SEQ = int(sys.argv[2]) if len(sys.argv) > 2 else 256
BATCH = int(sys.argv[3]) if len(sys.argv) > 3 else 32
HERE = os.path.dirname(os.path.abspath(__file__))
PKG = os.path.join(HERE, "models", f"bge-small-b{BATCH}-s{SEQ}.mlpackage")

db = os.path.expanduser("~/Library/Application Support/mailsearch/index.db")
con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
texts = [r[0] for r in con.execute(
    "SELECT subject || char(10) || substr(body, 1, 2000) FROM msgs ORDER BY rowid LIMIT ?", (N,))]
full = len(texts) // BATCH * BATCH

tok = AutoTokenizer.from_pretrained("BAAI/bge-small-en-v1.5")
enc = tok(texts[:full], padding="max_length", truncation=True, max_length=SEQ, return_tensors="np")
ids, mask = enc["input_ids"].astype(np.int32), enc["attention_mask"].astype(np.int32)


class Cls(torch.nn.Module):
    """bge pooling: CLS token of last hidden state, L2-normalized."""

    def __init__(self, m):
        super().__init__()
        self.m = m

    def forward(self, input_ids, attention_mask):
        h = self.m(input_ids=input_ids, attention_mask=attention_mask)[0][:, 0]  # torchscript mode returns a tuple
        return torch.nn.functional.normalize(h, dim=-1)


model = Cls(AutoModel.from_pretrained("BAAI/bge-small-en-v1.5", torchscript=True).eval())

# fp32 reference on CPU (torch) for parity.
t = time.time()
with torch.no_grad():
    ref = np.concatenate([
        model(torch.from_numpy(ids[i:i + BATCH]).long(), torch.from_numpy(mask[i:i + BATCH]).long()).numpy()
        for i in range(0, full, BATCH)])
print(f"torch fp32 CPU   {full / (time.time() - t):7.1f} docs/s (reference)", flush=True)

if not os.path.exists(PKG):
    t = time.time()
    ex = (torch.zeros(BATCH, SEQ, dtype=torch.int32), torch.ones(BATCH, SEQ, dtype=torch.int32))
    traced = torch.jit.trace(model, ex)
    ml = ct.convert(
        traced,
        inputs=[ct.TensorType("input_ids", shape=(BATCH, SEQ), dtype=np.int32),
                ct.TensorType("attention_mask", shape=(BATCH, SEQ), dtype=np.int32)],
        outputs=[ct.TensorType("embedding")],
        convert_to="mlprogram",
        compute_precision=ct.precision.FLOAT16,
        minimum_deployment_target=ct.target.macOS14,
    )
    ml.save(PKG)
    print(f"converted in {time.time() - t:.1f}s -> {PKG}", flush=True)

for name, cu in [("CPU_ONLY", ct.ComputeUnit.CPU_ONLY), ("CPU_AND_GPU", ct.ComputeUnit.CPU_AND_GPU),
                 ("CPU_AND_NE", ct.ComputeUnit.CPU_AND_NE), ("ALL", ct.ComputeUnit.ALL)]:
    t = time.time()
    m = ct.models.MLModel(PKG, compute_units=cu)
    load = time.time() - t
    t = time.time()
    m.predict({"input_ids": ids[:BATCH], "attention_mask": mask[:BATCH]})
    first = time.time() - t
    t = time.time()
    out = [m.predict({"input_ids": ids[i:i + BATCH], "attention_mask": mask[i:i + BATCH]})["embedding"]
           for i in range(0, full, BATCH)]
    secs = time.time() - t
    v = np.concatenate(out).astype(np.float32)
    cos = (v * ref).sum(1)
    print(f"coreml {name:11} load {load:5.2f}s first {first:5.2f}s steady {full / secs:7.1f} docs/s"
          f" | cosine vs fp32 mean {cos.mean():.5f} min {cos.min():.5f} below0.99 {(cos < 0.99).sum()}/{full}",
          flush=True)
