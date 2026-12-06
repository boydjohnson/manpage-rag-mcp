# Licences of the model weights

`manpage-mcp-server` compiles model weights into its binary (DESIGN.md §47), so a
release redistributes somebody else's work and has to carry the permission
that makes that allowed. §54 is the check; these are the texts it found.

Neither upstream *model* repository on Hugging Face ships a licence file —
both declare a licence in their card metadata only, which is why each text
here records where it actually came from. The digests are of the bytes in
this directory; `cargo test -p manpage-embed --test licences` asserts they still
match, so an edit to a licence text fails the suite rather than riding along
in a release.

| File | Covers | Declared | Text taken from |
|---|---|---|---|
| `bge-small-en-v1.5.MIT.txt` | the encoder, compiled in | `license: mit` | FlagOpen/FlagEmbedding, the file its model card links to |
| `ms-marco-MiniLM-L6-v2.Apache-2.0.txt` | the reranker, **not** in the binary | `license: apache-2.0` | apache.org, because no upstream copy exists |

The reranker's text is here because `models/README.md` tells a reader to
fetch those weights and a build that links them would ship them. §47.5 and
§50.4 both measured a release binary and found no reranker byte in it, so
today it is prospective. Having it ready is cheaper than discovering the
question during a release.

This project's own licence is not here, because it is not third-party:
`LICENSE-MIT` and `LICENSE-APACHE` are at the repository root. `LICENSE-MIT`
is derived from `bge-small-en-v1.5.MIT.txt` in this directory with the
copyright line replaced, so the two cannot drift apart in their permission
wording; §54.5 is why, and a test asserts the one-line difference.
