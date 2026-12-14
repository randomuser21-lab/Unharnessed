# Benchmark harness

A reproducible benchmark for one Unharnessed binary against a fixed suite
(`benchmarks/suite.json`): each prompt runs (optionally repeated, optionally
in parallel jobs) against the binary, and per binary version (sha256 +
version + profile) the harness writes results under
`benchmarks/results/<key>/` (`runs.jsonl`, `summary.json`, `meta.json`).

## Layout

```
benchmarks/
  run.py       runner: runs the suite's prompts against one binary, records
  suite.json   the fixed prompt suite
  results/     recorded runs (one directory per binary identity)
```

## Run

```
python3 benchmarks/run.py --binary target/release/unharnessed \
    [--out benchmarks/results] [--suite benchmarks/suite.json] \
    [--model ID] [--repeats N] [--jobs N] [--offline] \
    [--build-missing {none,dev,release}]
```

Nothing is installed and nothing is uploaded; the runner is standard-library
only. Per binary version the harness records the binary identity (sha256,
version, profile), the suite and tool versions, and for each run its
duration, exit code, token usage and peak memory in
`runs.jsonl`/`summary.json` under `benchmarks/results/<key>/`.
