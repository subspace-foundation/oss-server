# release/

What goes into the server download besides the programs. `.github/workflows/release.yml`
uses all of it; nothing here runs on a zone.

| File | What it is |
|---|---|
| `make-zone.sh` | Writes the zone in the download: the bundled zone, open to everyone, on port 5000, with the packs in `zone-packs.txt` |
| `zone-packs.txt` | Which pack zips from oss-client go in, and which are offered from the first start |
| `test-make-zone.sh` | Writes that zone, starts a server on it and pings it (CI's Linux job runs it) |
| `start/` | The double-click start scripts, one per platform |
| `START-HERE.txt` | The first thing a downloader reads: start, play, invite friends, add packs |

Try it locally, with an oss-client checkout beside this one:

```sh
cargo build -p oss-server
release/test-make-zone.sh --server target/debug/oss-server --client ../oss-client
```

A dry run of the whole release (every platform, no release made) is a manual run of the
Release workflow with `dry_run` ticked; the archives are that run's `release-files` artifact.
