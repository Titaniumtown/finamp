# Changed copies of dependencies

Crates the engine builds from a copy kept here in place of the released
one, because it needs a change the released one does not have. Each is
wired in through `[patch.crates-io]` in the engine's `Cargo.toml`, keeps
its own licence, and marks every change with a comment that starts
`RustyAmp:`.

| Crate | From | What is changed |
| --- | --- | --- |
| `symphonia-codec-aac` | 0.6.1 (MPL-2.0) | Decodes up to eight channels, where the original refuses more than two |

To move one to a newer release: copy the new release over it and make the
marked changes again (`grep -rn "RustyAmp:" vendor/`).
