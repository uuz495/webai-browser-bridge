# ChatGPT engine A/B parity harness

Milestone C5 adds an offline-first harness for comparing the legacy `python` ChatGPT engine with the first-party TypeScript engine behind `chatgpt_engine="rust_ts"`. It does not change the default engine. The default remains `python` until repeated live parity runs are green.

## Offline comparison from existing run directories

After running the same task once with each engine, compare the two runner output directories:

```sh
node --experimental-strip-types scripts/ab-parity.ts --from-dirs /path/to/python/out /path/to/rust_ts/out
```

The script reads `status.json`, `reply.md`, and every regular file under `downloads/`. Download parity is based on `name -> sha256`, which is the authoritative signal for generated file equivalence.

The script prints a structured JSON report followed by a human summary. It exits `0` when the parity bar passes and non-zero when it fails.

## Parity bar

The default parity bar requires:

1. the same terminal runner status, such as `done` vs `done`;
2. the same model-trust gate outcome, including the gate verdict and claimed model when available;
3. identical download fingerprints by relative filename and SHA-256;
4. either byte-identical replies or reply similarity at or above the default threshold of `0.82`.

Reply similarity is deliberately tolerant because two live ChatGPT Pro runs are not expected to be byte-identical. The report still exposes exact reply equality separately. Use `--similarity-threshold <0..1>` to tune the bar, or `--strict-reply` / `--require-identical` when a byte-for-byte reply match is required.

## Owner-operated live mode

Live mode requires the owner-machine visible Atlas CDP service. The same script can submit the task twice through the dispatcher and wait for both terminal results:

```sh
node --experimental-strip-types scripts/ab-parity.ts \
  --base-url http://127.0.0.1:8765 \
  --prompt-file task.md \
  --attach ./input.dat
```

Live mode submits two ChatGPT tasks with the engine selector field `chatgpt_engine`, once as `python` and once as `rust_ts`. If the dispatcher uses a different selector name, pass `--engine-field <name>`. The script then loads the returned `out_dir` values and runs the same comparison used by `--from-dirs`.

## Flip procedure

Only flip the default from `python` to `rust_ts` after repeated green parity reports across representative tasks, including tasks with uploads, exfil checks, model-trust gate enforcement, and download capture. Keep the JSON parity reports as release evidence. If any run has terminal status drift, gate drift, missing downloads, SHA-256 mismatches, or reply similarity below the chosen threshold, treat it as a blocker and keep the default on `python`.
