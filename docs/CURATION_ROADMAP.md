# Curation, remote access and other media: research and plan

This plan is based on three research passes in December 2026:
- a survey of this codebase;
- web research on automated book curation;
- web research on curating music and other media.

It covers three requests, one section each:
1. More automated curation of the book collection.
2. A web interface you can reach remotely, to curate from anywhere.
3. Extending curation to music, and later to other media.

The decisions still open are listed at the end.

---

## 1. Where we stand

**Duplicate detection is the strongest part of the app.** It checks evidence in tiers (`dedupe.rs` `Strength`):
- a BLAKE3 byte hash;
- a valid shared ISBN;
- exact and fuzzy title/author;
- PDF page hashes plus text MinHash, which catch re-saves and scan-vs-OCR copies (`pdf_similarity.rs`).

Around the tiers sit false-positive guards, complete linkage, crash-isolated PDFium workers, a resumable scan → hash → fingerprint → dedupe job chain, bulk resolve with undo, and exemptions.

**Outside duplicates, automation is thin:**
- **Metadata fetch** uses Google Books, Open Library and WASM plugins, but works one book at a time. There is no bulk or automatic matching.
- **ISBNs are never read from page text,** only from embedded metadata.
- **Fix titles** cleans junk titles. It never takes authors from file names, and the `filename_pattern` setting is unused.
- **Every scanned file is its own book.** `grouping::group` is written but not wired in.
- **Full-text search has a complete query side (FTS5),** but nothing extracts text into it, so the index is empty.
- **`lexmechanic_ai` (six LLM providers) is unused.** There are no embeddings and no OCR engine.

**Remote access works on a trusted LAN only.** The UI is a plain browser app with relative URLs, and desktop-only actions are hidden behind `isTauri()`. But:
- authentication is HTTP Basic with plaintext passwords;
- `--ssl-*` is declared but not implemented;
- bans are off by default;
- read-only users, `trusted_ips` and `local_write` are not enforced;
- `guard.rs` refuses `https://` origins and public DNS names, so a TLS reverse proxy or a Tailscale `*.ts.net` name breaks today;
- there is no narrow or mobile layout;
- the desktop app's server listens on 127.0.0.1 on a random port, and the library writer lock blocks a second server on the same library.

**The data model is book-shaped throughout:** calibre's `books` table, ISBN, series, the ebook extension list, metadata dispatched by extension, PDF covers, and title/author/ISBN dedupe.

**Parts that generalize as they stand:** BLAKE3 identity, the change log, jobs, custom columns, template organize, the evidence tiers, and the WASM FileType/MetadataSource plugin types.

---

## 2. Automated book curation: what's possible

### The core idea

**Every automated step makes a scored proposal; nothing writes directly.** This is the pattern from beets (music) and Paperless-ngx (documents).

1. A proposal records `{field, old, new, source, evidence (text snippet or page image), score}`.
2. A weighted *distance* across fields decides what happens:
   - strong matches apply automatically, if you allow it;
   - medium matches wait in a review queue;
   - a gap test against the second-best candidate stops ties from auto-applying.
3. In the review queue you accept or reject in bulk, grouped by rule. For example, "set publisher = Sine Nomine on 47 books" is one click.
4. Everything you accept goes through the existing change log, so a batch can be undone.

We already do this for duplicates (plan → preview → execute → undo). The work is to generalize it.

### Ideas, ranked

Value and effort are for this collection: mostly PDFs, many scans and RPG books.

| # | Idea | How | Value | Effort |
|---|---|---|---|---|
| 1 | **Review queue** for all metadata proposals | Generalize the dedupe plan/resolve flow; beets-style distance and thresholds | High (enables everything else) | M |
| 2 | **ISBN/DOI harvesting from page text** | PDFium text of the first ~15 and last ~5 pages. Check digits validated. Ranked higher near "ISBN", "©" or "printing", lower in bibliographies. Edition and printing taken from the printing line. | High | S |
| 3 | **Local catalog matching** | Open Library monthly dumps (editions about 9 GB) and Wikidata, loaded into SQLite FTS5: no rate limits, no privacy leak. Crossref for DOIs; LoC SRU for LCC/Dewey; Google Books, Hardcover and ISBNdb only to fill gaps. | High | M–L |
| 4 | **Bulk metadata matching** | Ideas 2 and 3, plus title/author from file name and folder (wire up `filename_pattern`), fed into idea 1 | High | M |
| 5 | **Best-copy quality score** | Weights for: text layer (native, good OCR, bad OCR, none), effective DPI, page count vs catalog, bookmarks, color, lossy JBIG2/JPEG penalty, metadata completeness. Configurable, and the UI shows why a copy won. | High | M |
| 6 | **Selective OCR of identification pages only** | Run `oar-ocr` (Rust, ONNX, PP-OCRv5/6) on the cover, title page, copyright page and contents (about 8 pages) of image-only PDFs. Full OCR stays a separate opt-in job (ocrmypdf `--mode skip -O1`, keeping the original). | High (scans) | M |
| 7 | **Vision model reads the cover and title page into JSON** | Local Qwen3-VL or PaddleOCR-VL via llama.cpp; optional Claude Haiku 5.5 Batch for what's left. Must quote what it saw; ISBNs are always checksum-validated and cross-checked. | High for RPG books and scans | M |
| 8 | **Group formats and editions into works** | Wire up `grouping::group`; Open Library work IDs; MinHash bands. Jaccard of 0.8 or more is the same text; 0.4–0.8 is another edition. | Med–High | M |
| 9 | **Fill the full-text index** | Feed the existing (empty) FTS5 index from PDFium text; OCR'd text later | Medium | S–M |
| 10 | **Rules engine** | Paperless-style any/all/regex/fuzzy/"learned" rules (for example: text contains "Stars Without Number" → system:SWN). Rules make proposals. | Med–High | M |
| 11 | **Embeddings and semantic search** | One vector per book (title + contents + intro) with fastembed-rs (bge-small or EmbeddingGemma), stored in sqlite-vec. Gives "find similar" and search by meaning. | Medium | M |
| 12 | **Zero-shot tagging and classification** | Class from a catalog match first (LCC/Dewey/subjects); otherwise compare against label embeddings; send only ambiguous cases to an LLM. Learns from tags you accept. | Medium | M |
| 13 | **Watch folder, staged import** | Polling with an mtime/size index, since change events on NAS shares (SMB/NFS) are unreliable. Waits until the file stops changing, hashes it, identifies it, and puts it in the inbox for review. | Medium | S–M |

### Cost at 100,000 books

Approximate, on an 8-core machine:

| Step | Time / cost |
|---|---|
| Text, ISBN and page hashes (born-digital) | Hours |
| OCR of identification pages for about 30,000 scans | About 10–25 h on CPU |
| Full OCR of all scans | Weeks on CPU, so only on request |
| One embedding per book | 3–14 h |
| Local 7B vision model, on the roughly 20–40% that idea 2 doesn't resolve | Days, needs a GPU |
| Claude Haiku 5.5 Batch on about 20,000 hard books (3k text tokens + 2 page images each) | Under about $10. All 100k would be about $40; Sonnet would be about $700. |

**Privacy defaults:**
- local-only unless you opt in per job;
- the cloud step sends only a few rendered pages, never whole files, and can drop file paths;
- local catalog dumps mean even ISBN lookups don't leave the machine.

### Patterns to copy

- **beets:** distance scoring, thresholds, a "timid" mode that confirms everything.
- **Paperless-ngx:** a learned "auto" match that trains only on items you confirmed.
- **calibre Find Duplicates:** an exemption list, which we already have.
- **Booklore:** a mode that never modifies files.
- **Readarr** shut down because its single metadata backend died. Don't depend on one source.

---

## 3. Remote web interface

**Recommendation:** no second UI. The existing Vue app already runs in a plain browser. What's missing is safe exposure, plus a layout that works on a phone. Do this as a **headless or desktop "share" mode** of the same server.

1. **How it's served.** Two options:
   - a desktop setting, "Allow remote access", which restarts the bundled server with auth on a fixed port and a chosen address;
   - a headless `lexmechanic_srv` run as a service, for example next to the NAS.

   The writer lock already prevents two servers on one library.
2. **Real authentication:**
   - salted password hashes (argon2) instead of plaintext;
   - a login page with an HttpOnly, SameSite=Strict session cookie instead of Basic auth;
   - bans on by default when listening beyond loopback;
   - read-only users enforced;
   - optionally, per-user library limits.
3. **TLS or reverse proxy.** Fix `guard.rs` to accept configured public host names and `https://` origins: an allow-list option, `--trusted-host`. Then one of:
   - (a) **Tailscale or WireGuard (recommended):** nothing is exposed to the internet, and Tailscale's own HTTPS certificates work.
   - (b) a reverse proxy (Caddy or nginx) that handles TLS;
   - (c) native TLS with `rustls` using `--ssl-certfile/--ssl-keyfile`, which already exist as flags.
4. **What a remote user can and can't do:**
   - Browser-only users can't use "Show in folder", folder pickers or "Open file". These are already hidden.
   - Imports by path refer to folders on the **server**, so the import dialog needs a server-side folder browser that is limited to allowed roots.
   - Uploads already work.
5. **Phone and tablet layout:**
   - collapse the table to a card list below about 700 px;
   - side panels become full-screen sheets;
   - touch targets for select and bulk actions;
   - curating on a phone works mainly through the review queue from section 2: swipe to accept or reject.

**Effort:**
- **M:** auth, guard and the remote toggle.
- **M:** the mobile layout.
- **S:** the server-side folder browser.

---

## 4. Music and other media

**Recommendation: separate libraries per media type on a shared core.** Keep books in calibre's `metadata.db`, untouched and fully compatible. Give each new media type its own SQLite database, with a schema shaped for that media.

### Why not stretch calibre's schema

Music is a hierarchy that books don't have:

| Entity | Meaning |
|---|---|
| Artist | The performer. |
| Release group | "The album". |
| Release | One pressing or edition of it. |
| Medium | One disc of a release. |
| Track | One position on a medium. |
| Recording | The audio itself, which can appear on many releases. |

Stretching calibre's schema to hold this would turn each album into a "book" with a dozen formats, and calibre would show thousands of fake books.

### The shared core

Most of the shared core already exists for books, and becomes `lexmechanic_core`:
- jobs;
- trash with undo;
- the change log;
- BLAKE3 identity and path safety;
- the review queue;
- the web shell, auth and settings.

### Per-media plugins

Each media type implements one set of Rust traits, compiled in, not loaded at runtime:

| Trait | What it does |
|---|---|
| `Scanner` | Walks the folders and reads tags. |
| `Identifier` | Finds candidates by fingerprint, ISBN or hash. |
| `MetadataSource` | Fetches from MusicBrainz, Discogs, ComicVine and so on. |
| `Matcher` | Scores candidates with the beets-style distance. |
| `DuplicateStrategy` | Groups files and labels each group as a true duplicate, an alternate edition or a compilation copy. |
| `QualityRanker` | Picks the keeper using a Lidarr-style profile, for example FLAC 24-bit > FLAC > MP3 320 > V0. |
| `Organizer` | Naming templates and a move plan. |
| `TagWriter` | Writes tags back into the files. |

Plugins only **propose**. The core alone **executes**, through trash and the change log, so the safety guarantees stay in one audited place.

### Music stack

| Purpose | Tools |
|---|---|
| Tags | `lofty`: ID3, Vorbis, MP4 and APE |
| Decoding | `symphonia` |
| Fingerprints | `rusty-chromaprint`. Check it against `fpcalc` first; `fpcalc` is the fallback. |
| Identification | AcoustID, then MusicBrainz, with heavy local caching |
| Rate limits | AcoustID 3 req/s; MusicBrainz 1 req/s |
| Album art | Cover Art Archive |
| Duplicate keys | Fingerprint (it survives transcoding); recording ID; release-group ID |

### Phases

None of these phases changes the book side.

1. **Extract `lexmechanic_core`.** Move trash/undo, the change log, jobs, hashing and the review-queue proposal type out of the book code. The book tests stay green.
2. **Library registry and switcher.** Each library has a type, a root and a database. The trash, change-log and review screens stop being book-specific.
3. **Music, read-only.** `music.db`, a lofty scanner, file facts (codec, bitrate, bit depth, duration, hash), and browsing by artist, album and track. Exact duplicates come free from the core.
4. **Identification.** Fingerprinting, AcoustID and MusicBrainz. Everything goes into the review queue.
5. **Duplicates and quality.** A profile picks the keeper; the rest go to trash with undo.
6. **Tag write-back and organizing,** previewed first and recorded in the change log.
7. **Later media, cheapest first:**
   - audiobooks (M4B; reuse the audio stack);
   - comics (CBZ with ComicInfo.xml);
   - photos (EXIF and perceptual hash);
   - video (ffprobe);
   - ROMs (No-Intro/Redump hash lists).

**Side benefit for books:** the same `image_hasher` perceptual hashes plug into the existing scan-vs-OCR near-duplicate work.

---

## 5. Suggested order

1. **Review queue, ISBN harvesting and bulk metadata matching** (section 2, ideas 1, 2 and 4). This is the biggest win for the collection you have now.
2. **Remote access: auth, guard and a remote toggle**, with Tailscale as the documented setup.
3. **Local catalog dumps and the best-copy score** (section 2, ideas 3 and 5).
4. **Mobile layout and review-queue swiping.**
5. **OCR and vision models for scans** (section 2, ideas 6 and 7).
6. **`lexmechanic_core` extraction,** then music phases 2–6.
7. **Embeddings, rules and semantic search.**

## Decisions (2026-12-23)

- **Remote access is through Tailscale.** Nothing is exposed to the internet. The guard accepts the tailnet name, and we still add real logins with hashed passwords.
- **Both server modes:** a remote toggle in the desktop app first, then a headless service, for example on the NAS.
- **The cloud step is opt-in per job.** Local processing comes first; you explicitly start a Claude Batch pass on the leftovers. It sends rendered pages only, never whole files.
- **Curation automation comes first:** the review queue, ISBN harvesting and bulk metadata matching.
- **Media design: not decided yet.** Separate per-media libraries on a shared core is the recommendation, to be confirmed before the music work starts.

## Sources

The research reports' main sources:
- beets: https://beets.readthedocs.io/en/v2.5.1/reference/config.html
- Paperless-ngx: https://docs.paperless-ngx.com/advanced_usage
- Open Library dumps: https://openlibrary.org/developers/dumps
- Crossref: https://crossref.org/documentation/retrieve-metadata/rest-api/access-and-authentication/
- Library of Congress API limits: https://www.loc.gov/apis/json-and-yaml/working-within-limits/
- `oar-ocr`: https://docs.rs/crate/oar-ocr
- OCRmyPDF: https://ocrmypdf.readthedocs.io/en/latest/advanced.html
- `gaoya`: https://github.com/serega/gaoya
- `image_hasher`: https://docs.rs/image_hasher
- fastembed-rs: https://github.com/Anush008/fastembed-rs
- sqlite-vec: https://github.com/asg017/sqlite-vec
- Claude pricing: https://platform.claude.com/docs/en/about-claude/pricing
- MusicBrainz API: https://musicbrainz.org/doc/MusicBrainz_API
- Picard glossary: https://picard-docs.musicbrainz.org/en/latest/about_picard/glossary.html
- Lidarr: https://wiki.servarr.com/lidarr/settings
- Navidrome persistent IDs: https://navidrome.org/docs/usage/configuration/persistent-ids/
- Audiobookshelf libraries: https://audiobookshelf.org/docs/documentation/libraries/common-content/overview
- `lofty`: https://docs.rs/crate/lofty/0.23.3/source/README.md
- Symphonia: https://github.com/pdeljanov/Symphonia
- `rusty-chromaprint`: https://lib.rs/crates/rusty-chromaprint

Unverified (the researchers could not confirm these):
- Hardcover's rate limit and ISBNdb's quotas;
- whether DriveThruRPG has a public catalog API;
- the maintenance status of `rusty-chromaprint` and `musicbrainz_rs`. Check these on crates.io before adopting.
