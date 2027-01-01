# Third-party notices

Source files in this repository that hold code or ideas ported from other projects, and those projects' licences. Crates this project depends on are listed separately, in the `THIRD-PARTY-NOTICES.txt` of each download (see `about.toml`).

## Match Engine

- **Project:** Match Engine, by Reclamation Labs: https://github.com/reclamation-labs/match-engine
- **Licence:** MIT (below).
- **Used in:**
  - `crates/oss-server/src/modules/matchmaking/matcher.rs`: how the rating matcher chooses entries (the preference order, patience, and searching the matches level by level, by their longest-waiting entry). The file carries this notice in its header.
  - `crates/oss-server/src/modules/matchmaking/board.rs`: how a leaderboard is ordered and its places given (by rating, then by name; equal ratings share a place). The file carries this notice in its header.

This project is not Match Engine, and is not made, endorsed or supported by Reclamation Labs.

```
MIT License

Copyright (c) 2026 Reclamation Labs LLC

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
