# webai-gate

`webai-gate` is the JSON stdin/stdout CLI for the `gate` Rust crate. It exposes the same pure security decisions that the Rust daemon links directly, without browser, network, async, or provider code.

## CLI contract

All subcommands read one JSON object from stdin and write one JSON object to stdout. Security denials such as upload rejection or path-jail rejection are reported as successful JSON classifications with `ok: false`; malformed JSON, invalid input shape, or unknown subcommands exit non-zero.

### `scan-upload`

Input:

```json
{"path":"/abs/file.txt","allow_large":false,"allow_binary":false,"allow_secret_like":false}
```

Output on allow:

```json
{"ok":true,"size":123,"hits":[]}
```

Secret-shaped names, paths, and content are allowed globally. Other validation failures still use
the rejection shape below (for example `binary`, `too-large`, `symlink`, or `archive`):

```json
{"ok":false,"reason":"binary","message":"...","hits":[]}
```

### `model-trust`

Input:

```json
{"answer":"Model: GPT-5.5 Pro\n...","elapsed_s":420,"min_hard_s":60,"min_soft_s":300}
```

Output:

```json
{"verdict":"ok","self_report_ok":true,"claimed":"gpt-5.5 pro","reason":""}
```

`verdict` is one of `ok`, `suspect`, or `reject`.

### `verify-download`

Parse a reply manifest:

```json
{"reply_text":"```text\nDOWNLOAD-MANIFEST\n<sha256>  artifact.zip\nEND-DOWNLOAD-MANIFEST\n```"}
```

or classify an expected/actual SHA-256 pair:

```json
{"expected":"<sha256>","actual":"<sha256-or-null>"}
```

Output includes `entries` for parsed manifests and/or `verdict` as `keep`, `mismatch`, or `missing`.

### `redact`

Input:

```json
{"text":"text that may contain credential-shaped strings"}
```

Output:

```json
{"redacted":"...","hits":[{"pattern":"...","start":0,"end":10}]}
```

All secret-pattern and decode-confirmed short Basic-auth spans are merged and replaced with `[REDACTED_SECRET]`; redaction repeats until the output scans clean or a fixed safety iteration cap is reached.

### `disclose`

Input:

```json
{"manifest":{"total_bytes":10,"entries":[],"overrides":{},"uploaded_artifacts":[]},"url":"https://chatgpt.com/?temporary-chat=true","zipped":false}
```

Output:

```json
{"text":"================= EXTERNAL REVIEW DISCLOSURE =================\n..."}
```

### `path-check`

Input:

```json
{"path":"/project/file.txt","roots":["/project"]}
```

Output:

```json
{"ok":true,"resolved":"/project/file.txt"}
```

or:

```json
{"ok":false,"reason":"requested path contains parent traversal"}
```
