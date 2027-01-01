# spectra rules

`spectra rules [--json] [--snapshot ID] [--rules FILES] [--rules-config FILE]`
evaluates the built-in recommendations, and any rule files, against a live or
stored snapshot. `rules list`, `rules explain <rule-id>` and `rules validate`
work on the rules themselves. The rule format is in
[Recommendations engine](../../design/recommendations-engine.md).

## rules lint

`spectra rules lint [--json] --rules <rules.yml[,more.yml]>` answers one
question about rule files: can every rule fire, without repeating or
contradicting another one? The answer holds for every possible snapshot. It
reads only the files: it takes no snapshot.

```text
refuted: some rules can never fire, repeat another or contradict it
  dead           heap-over-ram  never fires: no snapshot satisfies its match (arithmetic on int and uint is an error: convert one with double())
  shadowed       process-larger  only fires when process-large (medium) fires for the same subject
Evidence:
  rules.yml:2: heap-over-ram: match: item.max_heap_mb / host.ram_mb > 0.6
  rules.yml:11: process-large: match: item.rss_kib > 1024 * 1024
  rules.yml:17: process-larger: match: item.rss_kib >= 2097152 && item.command != "java"
```

| Outcome | Exit code | Meaning |
| --- | --- | --- |
| `proved` | `0` | No finding, and everything the answer rests on was modelled. |
| `refuted` | `1` | At least one finding. |
| `unsupported` | `3` | No finding, but something listed under `unsupported` could hide one. |
| `unknown` | `3` | No finding, but some rules have too many cases to check. |

A usage error, or a rule file that does not load, exits `2`.

| Finding | Meaning |
| --- | --- |
| `dead` | Nothing makes the match true. A missing field or mixed number types are errors, and an error never fires. |
| `shadowed` | Whenever the rule fires, another rule that is at least as severe fires too, so it adds no new case. |
| `contradictory` | Both rules can fire at once, with the same message but another severity or fix, or with the same match but another severity. `facts` is an example. |

Rules are compared only when they have the same `for_each` and the same
`subject`. All findings are still printed by `spectra rules`, shadowed or not,
so a shadowed rule that gives more specific advice can be right as it is.

The lint covers comparisons of a fact with literals, `in`, `has()`,
`startsWith()`, null tests, list sizes, and adding a literal to an integer fact
or subtracting one. Other functions (`matches()`, `percent()`), list macros
such as `exists()`, and comparing two facts are listed as `unsupported`, unless
the rest of the match already decides the answer. So are facts that are
computed from one another, such as `host.ram_mb` and `host.ram_bytes`, when a
match needs both.

The lint does not know which values a fact takes in practice: a rule that
compares `host.os_name` with a misspelled name is not reported. The built-in
rules are code, not CEL, and are not checked.
