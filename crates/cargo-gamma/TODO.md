# Deferred work

- Preserve missing-shard evidence across staged `--json-report` merges. `rebuild`
  currently writes `shard: None` with `population_complete: false`, so this
  pre-existing staged-merge schema behavior remains deferred from PR #483.
