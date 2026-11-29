# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["coremltools>=8.3", "torch==2.7.0", "transformers<4.50", "numpy<2.3"]
# ///
"""Convert BAAI/bge-small-en-v1.5 to a Core ML ML Program for mailsearch semantic search.

Run once on a Mac with network access (or a filled Hugging Face cache):

    uv run scripts/convert_bge.py [OUT_DIR] [--seq 256] [--batch 32]

OUT_DIR defaults to ~/Library/Application Support/mailsearch/models. It writes:
  bge-small-b{B}-s{S}.mlpackage  the model (fp16, fixed batch x seq shapes, CLS pooling + L2 norm)
  tokenizer.json                 the WordPiece tokenizer the Rust code loads
  reference.json                 fp32 torch vectors for a few fixed texts (parity test in src/embed.rs)

For an air-gapped Mac, copy OUT_DIR there. mailsearch itself never downloads anything.
"""

import argparse
import json
import os
import shutil

import coremltools as ct
import numpy as np
import torch
from transformers import AutoModel, AutoTokenizer

MODEL = "BAAI/bge-small-en-v1.5"
# Fixed, made-up texts (no real mail). The last one is longer than 256 tokens to test truncation.
TEXTS = [
    "Invoice #100234 from Acme Supply\nInvoice #100234 for $412.50 is attached. Payment is due in 14 days.",
    "Your hotel booking in Chicago\nWe look forward to welcoming you on March 3. Check-in starts at 3 pm.",
    "Lunch on Friday?\nCafé at noon? Résumé attached, naïve question about the coöperative.",
    "Re: quarterly report\nThanks, I will review the numbers tonight.",
    "a",
    "Flight AA 2231 Boston to Denver delayed by 45 minutes. Gate B12.",
    "Your library hold is ready for pickup at the front desk until next Monday.",
    "Weekly digest\n" + " ".join(f"item {i} covers storage, search, and terminal tools." for i in range(60)),
]


class Cls(torch.nn.Module):
    """bge pooling: CLS token of the last hidden state, L2-normalized."""

    def __init__(self, m):
        super().__init__()
        self.m = m

    def forward(self, input_ids, attention_mask):
        h = self.m(input_ids=input_ids, attention_mask=attention_mask)[0][:, 0]
        return torch.nn.functional.normalize(h, dim=-1)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out", nargs="?", default=os.path.expanduser("~/Library/Application Support/mailsearch/models"))
    ap.add_argument("--seq", type=int, default=256)
    ap.add_argument("--batch", type=int, default=32)
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)

    tok = AutoTokenizer.from_pretrained(MODEL)
    model = Cls(AutoModel.from_pretrained(MODEL, torchscript=True).eval())

    pkg = os.path.join(a.out, f"bge-small-b{a.batch}-s{a.seq}.mlpackage")
    ex = (torch.zeros(a.batch, a.seq, dtype=torch.int32), torch.ones(a.batch, a.seq, dtype=torch.int32))
    ml = ct.convert(
        torch.jit.trace(model, ex),
        inputs=[ct.TensorType("input_ids", shape=(a.batch, a.seq), dtype=np.int32),
                ct.TensorType("attention_mask", shape=(a.batch, a.seq), dtype=np.int32)],
        outputs=[ct.TensorType("embedding")],
        convert_to="mlprogram",
        compute_precision=ct.precision.FLOAT16,
        minimum_deployment_target=ct.target.macOS14,
    )
    if os.path.exists(pkg):
        shutil.rmtree(pkg)
    ml.save(pkg)

    tok.backend_tokenizer.save(os.path.join(a.out, "tokenizer.json"))

    enc = tok(TEXTS, padding="max_length", truncation=True, max_length=a.seq, return_tensors="pt")
    with torch.no_grad():
        ref = model(enc["input_ids"], enc["attention_mask"]).numpy()
    with open(os.path.join(a.out, "reference.json"), "w") as f:
        json.dump({"model": MODEL, "seq": a.seq, "texts": TEXTS,
                   "input_ids": enc["input_ids"].tolist(), "embeddings": ref.round(6).tolist()}, f)
    print(f"wrote {pkg}, tokenizer.json, reference.json in {a.out}")


if __name__ == "__main__":
    main()
