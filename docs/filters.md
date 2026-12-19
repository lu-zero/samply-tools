# Filters

`--match` (and `--where` on `attr`) keeps only the frames that match:

```
FILTER := atom (("and" | "or") atom)* | "not" FILTER | "(" FILTER ")"
atom   := field op value
field  := name | dso | thread | process | category
op     := == | != | =~ | !~
value  := "quoted text" | /slash quoted/ | bare-word
```

- `==` and `!=` compare the whole value.
- `=~` and `!~` are **case-sensitive substring** matches, not regular
  expressions: `name =~ /malloc/` keeps a frame whose name contains `malloc`.
- `not` binds tighter than `and`, which binds tighter than `or`; parentheses
  override.
- Quoted values take `\"` and `\\`; slash values take `\/` and `\\`; any other
  backslash is literal.
- An empty filter is a usage error, never "match everything".

## One rule for every query

A filter selects frames. Walking a sample from its innermost frame to the root:

1. non-matching frames are skipped;
2. self time goes to the innermost matching frame;
3. total time goes to each matching group, once per group;
4. a sample with no matching frame contributes nowhere;
5. with `--self`, the walk stops at the innermost matching frame.

`folded`, `tree` and `diff` all use this same walk, so `--match` cannot mean
one thing in `top` and another in `tree`. Under a filter, `total()` is the sum
of the kept rows, which can be less than the run's weight.

## Examples

```console
$ samply-q top --match 'name =~ "malloc" or dso == "libc.so.6"' run.jslb.gz
$ samply-q stat --group-by thread --match 'thread != "worker"' run.jslb.gz
$ samply-q tree --match 'name == "main"' --direction callers run.jslb.gz
$ samply-q fold --match 'thread == "worker" and not name =~ "idle"' run.jslb.gz
```

The `name` a filter sees is the name the row will show: a sidecar-resolved name
counts, not just the profile's own placeholder.
