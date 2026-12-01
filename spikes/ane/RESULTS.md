# Neural Engine spike: results

Date: 2026-11-29. Machine: Apple Silicon Mac, macOS 27.
Model: `BAAI/bge-small-en-v1.5` ONNX (133 MB), CLS pooling + L2 norm, 384 dims.
Input: subject + first 2,000 body chars from the mailsearch index; fixed shape batch 32 x 256 tokens.
Runtime: `ort` 2.0.0-rc.15 (ONNX Runtime 1.31), CoreML EP with MLProgram, static input shapes.

Option 1 ran from a Rust spike crate (`ort` + `tokenizers`). It lost, so the crate was removed; it is in
the git history. Option 3 is `coreml_spike.py` (below).

## Option 1: ONNX Runtime + CoreML execution provider

| Backend | Steady docs/s (512 docs) | Session load | First batch |
| --- | --- | --- | --- |
| CPU (ORT default EP) | 22.7 | 0.5 s | 2.2 s |
| CoreML, CPUAndNeuralEngine | 16.6 - 16.9 | 2.0 s | 2.8 s |
| CoreML, CPUAndGPU | 16.6 | 1.3 s | 3.2 s |
| CoreML, ALL | 16.8 | 2.1 s | 3.5 s |
| CoreML, CPUOnly | 16.8 | 1.0 s | 2.5 s |

- CoreML takes 562 of 623 graph nodes, split into **38 partitions**. Every batch crosses the CPU/CoreML boundary dozens of times.
- ANE run is the same speed as CoreML forced to CPU only, and its vectors match CPU exactly (min cosine 1.00000 on 512 docs). fp16 ANE math would drift slightly. Conclusion: almost no work lands on the ANE.
- `powermetrics --samplers ane_power` not run (needs sudo). Evidence above already says the ANE is idle; run it only to confirm.

**Verdict: option 1 loses.** CPU ORT is ~35% faster than any CoreML EP setting. At 22.7 docs/s, embedding 39k messages on CPU takes ~29 min.

## Option 3: coremltools ML Program (fp16, one graph)

`coreml_spike.py` (uv: coremltools 8.x, torch 2.7.0, transformers <4.50) converts bge-small with fixed
batch x seq shapes in ~5 s (`models/bge-small-b{B}-s{S}.mlpackage`, gitignored) and times each compute unit
on the same 512 mail texts. Parity is cosine vs the torch fp32 output.

| seq x batch | torch fp32 CPU | CoreML CPU_ONLY | CoreML GPU | CoreML ANE | CoreML ALL |
| --- | --- | --- | --- | --- | --- |
| 256 x 32 | 138 | 287 | **995** | 291 (load 19 s) | 511 |
| 256 x 8 | 123 | 278 | **842** | 297 | 289 |
| 128 x 32 | 307 | 710 | **1973** | 814 | 949 |
| 128 x 8 | 240 | 549 | **1489** | 869 | 868 |

(docs/s, steady state)

- Parity: every Core ML backend min cosine >= 0.9989, mean >= 0.9998. ANE drifts slightly (fp16), so it really ran.
- GPU wins at every shape: 39k messages in ~20 s (seq 128) or ~40 s (seq 256), vs ~29 min on ORT CPU.
- ANE beats CPU only at seq 128 (~1.5x), never beats GPU. First ANE load compiles the model (2-19 s; cached afterwards by Core ML).
- ORT CPU in the Rust spike (22.7 docs/s) is ~6x slower than torch CPU on the same shapes; not investigated, since Core ML wins anyway.
- Not measured: power draw (`sudo powermetrics --samplers ane_power,gpu_power`), retrieval quality loss from seq 128 truncation.

## Verdict

- Use a converted Core ML ML Program, not the ORT CoreML EP.
- Backfill (39k docs): `CPU_AND_GPU`, seq 256 x batch 32 keeps more text at ~1,000 docs/s (~40 s total).
- New mail in `watch` (a few docs at a time): any unit is instant; prefer `CPU_AND_NE` if powermetrics shows it uses less power.
- The Neural Engine is not the win here; the GPU is. Core ML (one graph, fp16) is what makes either fast.

## Next

- Rust integration: load the compiled model with `objc2-core-ml` (`MLModel` + `MLMultiArray`), conversion stays an offline Python step.
- Measure power with powermetrics (needs sudo) for GPU vs ANE.
- Pick seq 128 vs 256 by retrieval quality on ~20 known queries.

## Not yet tried

- Option 2: Apple `NLContextualEmbedding` (built in, ANE-backed), compare retrieval quality.
- Cheaper CPU baseline: seq 128 (368/512 docs hit the 256 cap, so text length is the cost driver).

## Phase 2 step 7: model choice (2026-11-29, macOS 27.2.1)

Known-item test on 1,000 real messages (`cargo test --release retrieval_eval -- --ignored --nocapture`):
the subject is the query, only the body is embedded (chunks of up to 140 words), and the score is
where the message's own body ranks (best chunk per message). Only aggregates are recorded.

| Model | recall@1 | recall@10 | MRR | Embed time (~4,300 chunks + 1,000 queries) |
| --- | --- | --- | --- | --- |
| bge-small, seq 256 | 0.535 | 0.744 | 0.611 | 42.0 s |
| bge-small, seq 128 | 0.547 | 0.745 | 0.617 | 20.7 s |
| Apple NLContextualEmbedding (mean-pooled) | 0.123 | 0.302 | 0.183 | 88.3 s |

- Default: bge-small, seq 256. Seq 128 ties on this test and is twice as fast, but truncates most
  140-word chunks (p50 177 tokens); subjects mostly describe the start of a message, so this test
  cannot see that loss. Revisit with smaller chunks.
- Apple's contextual embedding is a token model, not a sentence model; mean pooling ranks poorly.
- Full store: 54,037 messages -> 232,284 chunks embedded in 581 s (~400 chunks/s, GPU).
- Throughput re-measured: ~490 docs/s on the GPU from Python and Rust; the 995 above did not reproduce.

## Power (2026-11-30, `scripts/sudo_powermetrics.sh 60`)

bge-small seq 256, batch 32, 60 s per unit. Watts from `sudo powermetrics` (model load not sampled);
chunks/s from a separate 20 s `bge_throughput` run per unit.

| Unit | Total W | Above idle W | chunks/s | mJ/chunk (above idle) |
| --- | --- | --- | --- | --- |
| idle | 0.37 | 0 | - | - |
| CPU + GPU | 12.05 | 11.68 | 471 | 24.8 |
| CPU + Neural Engine | 2.62 | 2.25 | 237 | 9.5 |
| CPU only | 5.86 | 5.49 | 202 | 27.2 |

- The Neural Engine uses ~2.6x less energy per chunk than the GPU, at half the speed.
- Full `embed` (232k chunks): GPU ~8 min / ~1.5 Wh, Neural Engine ~16 min / ~0.6 Wh. Keep the GPU.
- `watch` (a few messages at a time): the Neural Engine is the better unit.
- Neural Engine speed varied between runs (237-295 chunks/s), so mJ figures are +-20%.
