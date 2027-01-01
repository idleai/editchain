# Immutable operation replay

Run from the EditChain root with `cargo test --locked -p editchain-engine --test queries roundtrip`.

[operations.bin](operations.bin) holds fourteen encoded operations, each preceded by its byte length as an unsigned little-endian 32-bit integer. It contains no index, machine paths or generated revisions. [mod.rs](mod.rs) provides the typed records and exact blob inputs. The integer aliases below are full 32-byte big-endian IDs. The compatibility test compares the frozen bytes with each decoded and re-encoded record.

| Aliases | Recorded facts |
| --- | --- |
| 10, 20, 30 | Failure, proposed repair and review with explicit parents |
| 40 | Approval from 30 to 20, recorded separately from causal parents |
| 50, 60 | Failed check with external output and successful retry with inline output |
| 70 | Two different representations of one disputed ID |
| 80, 90, 100 | Common file base and two edits to the same path |
| 110 | Edit whose resulting snapshot is unavailable |
| 120, 130 | A correction to the proposal and a later file edit |

The archive order is 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 10, 120, 130 and the conflicting 70. Supply BASE, LEFT, RIGHT, NEW and LATE as defined in the fixture. Keep WITHHELD absent. Replay twice into a new directory and rebuild. Expect 12 accepted operations, two retained variants for 70, and only 110 missing content. The final history page at limit five contains 120 and 130.

To compare an older engine with the same inputs, run the tests in an isolated copy of that revision.

```sh
old="$(mktemp -d)"
git archive 4b4990b202a3e045f428933bf326a58405f80697 | tar -x -C "$old"
cases=crates/editchain-engine/tests/query_cases
# Use the fixture and tests before the newer scan API was added.
git archive 9090ed4024c398b6234a48abf4c8bafb580fb992 "$cases/roundtrip" "$cases/mod.rs" | tar -x -C "$old"
(cd "$old" && cargo test --locked -p editchain-engine --test queries roundtrip)
```

## Revision reads and recovery

Run `cargo test --locked -p editchain-engine --test queries roundtrip::files`.
The [revision tests](files.rs) follow both edits of path 42 from their common
base 80. For revisions 90 and 100, `needle` occupies bytes [6, 12) in each
result. Replacing [13, 14) changes the left branch into the right one.
Revision 110 has a recorded result whose blob is missing. Revision 130 edits
the left branch without changing either historical result.

The [recovery tests](files/recovery.rs) save a hit across an interrupted
index rebuild, then verify the original record and bytes after reopening.
They also cover missing comparison sides, warm reads after blob damage,
literal Unicode and CRLF offsets, and the first match in each field of a
large file. A diff can start inside a UTF-8 character. Apply its ranges to
bytes before decoding text.
