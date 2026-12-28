# Translating SDM

The window (`sdm-ui`) speaks English plus ten languages. All of them come from one set of
gettext catalogs that is compiled into `sdm-ui.exe`: no DLLs, no files next to the program.

> **Review status: every translation is machine-made and still needs review by a native
> speaker.** Each catalog says so in its header (`# Machine translation — needs review by a
> native speaker`, `X-Review-Status: machine-translated, not reviewed`). If you speak one of
> these languages, corrections are very welcome — see "Fix a translation" below.

| Code | Language | Plural forms | Review |
|---|---|---|---|
| `de` | Deutsch | 2 | machine, not reviewed |
| `es` | Español | 2 | machine, not reviewed |
| `fr` | Français | 2 (0 and 1 are singular) | machine, not reviewed |
| `pt-BR` | Português (Brasil) | 2 (0 and 1 are singular) | machine, not reviewed |
| `ru` | Русский | 3 | machine, not reviewed |
| `tr` | Türkçe | 2 | machine, not reviewed |
| `ar` | العربية | 6 | machine, not reviewed |
| `hi` | हिन्दी | 2 | machine, not reviewed |
| `zh-CN` | 简体中文 | 1 | machine, not reviewed |
| `ja` | 日本語 | 1 | machine, not reviewed |

Settings › Appearance › Language picks one; "Follow Windows" (the default) uses the first
Windows display language SDM has (`GetUserPreferredUILanguages`), mapped to the closest one:
`de-AT` → German, `pt-PT` → Brazilian Portuguese, any Chinese (including Traditional) →
Simplified Chinese, anything else → English. The choice is kept in `ui.json` (`"language"`),
like the theme.

## How it works

| Where the text is | Mechanism |
|---|---|
| `.slint` files (`apps/sdm-ui/ui`) | `@tr("Text")`, `@tr("{} of {}", a, b)`, plurals `@tr("{n} item" \| "{n} items" % count)`, context `@tr("context" => "Text")` |
| Rust (`apps/sdm-ui/src`) | `tr("Text")`, `trf!("Saved to {}", path)` / `trf!("{host} …", host = h)`, `trn!("{n} file", "{n} files", count)`, and `n_!("Text")` to mark a table entry that is translated later with `tr` |

* **Slint:** `apps/sdm-ui/build.rs` calls
  `slint_build::CompilerConfiguration::with_bundled_translations("lang")` and
  `.with_default_translation_context(DefaultTranslationContext::None)`. The compiler reads every
  `lang/<code>/LC_MESSAGES/sdm-ui.po` (the gettext domain is the crate name) and puts the
  strings into the binary. At run time `slint::select_bundled_translation(code)` switches
  language; every `@tr` binding updates at once, no restart.
* **Rust:** `src/i18n.rs` embeds the same `.po` files with `include_str!`, parses them once and
  looks strings up by msgid; anything missing or empty falls back to English. Strings built in
  Rust (status line, row details, summaries, error messages) switch on the next update; the
  ones on screen are rebuilt right after you save the setting.
* Without a default context one msgid means the same thing everywhere. Where one English word
  needs two translations, give it an explicit context (`@tr("Can the download be resumed?" =>
  "Resume")`). Rust lookups don't use contexts.
* Placeholders use the Slint format on both sides: `{}` (next argument), `{0}` (by position),
  `{name}` (named, Rust only) and `{n}` (the count in plurals); `{{` and `}}` are literal braces.
  A translation may reorder named placeholders but must keep all of them (it may drop `{n}`
  from a plural form, e.g. Arabic "one file").

Not translated: messages that come from the SDM service (download errors, rule and backup
errors), the command-line tools, the browser extension and the web remote. Numbers and dates
keep the English format (`5.7 GB`, `2026-11-28 14:05`).

## Add or change strings (developers)

1. Write the English text with `@tr(...)` in `.slint` or `tr`/`trf!`/`trn!` in Rust. Never build
   a sentence from pieces when one string with placeholders works.
2. Re-extract and merge (Python 3, standard library only):

   ```
   python tools/i18n/extract.py --update
   ```

   This rewrites `apps/sdm-ui/lang/sdm.pot` and adds the new msgids (empty) to every catalog;
   translations of unchanged msgids are kept, unused ones are dropped.
   `python tools/i18n/extract.py --check` fails when the template is out of date (for CI).
   For the `.slint` part, `slint-tr-extractor --no-default-translation-context ui/*.slint`
   produces the same msgids; the script also reads the Rust calls.
3. `cargo test -p sdm-ui` checks the catalogs (see Tests). New empty entries show in English
   and are listed by `every_template_msgid_is_in_every_catalog`.

## Term lists

`tools/i18n/glossary/<code>.json` holds the term list each translation was made with
(download, pause, resume, queue, folder, link, site, sign in, …) plus style notes. Keep a
language consistent with it, and update it when a reviewer changes a term.

## Fix a translation

Edit `apps/sdm-ui/lang/<code>/LC_MESSAGES/sdm-ui.po` with any text editor or a PO editor
(Poedit, Lokalize, Weblate…), keeping:

* the placeholders (`{}`, `{n}`, `{host}`, `{{name}}`…) exactly, product names (SDM, yt-dlp,
  ffmpeg, Windows…) and search syntax (`site:`, `ext:`, `size:>1GB`…) untranslated;
* the `Plural-Forms` header and as many `msgstr[i]` as it says;
* no `#, fuzzy` flag: fuzzy entries are ignored (shown in English), like gettext does.

Then `cargo test -p sdm-ui` and `cargo run -p sdm-ui`. When a native speaker has reviewed a
catalog, change its header line to `X-Review-Status: reviewed by <name>, <date>` and its row in
the table above.

## Add a language

1. Create `apps/sdm-ui/lang/<code>/LC_MESSAGES/sdm-ui.po` with a header like the others
   (`Language:`, `Plural-Forms:` from the gettext/CLDR plural rules) — or copy `sdm.pot` there.
2. `python tools/i18n/extract.py --update`, then translate the entries.
3. In `src/i18n.rs`: add the language to `LANGUAGES` (code and its own name) and, if its plural
   rule is new, to `plural_index` (`plural_rules_match_the_catalog_headers` compares the two).
   Map Windows tags in `closest` if the code alone isn't enough.
4. `cargo test -p sdm-ui`; check the screens with
   `cargo test -p sdm-ui language_snapshots -- --ignored` (PNGs in `target/ui-snapshots/lang`).

## Tests

* `i18n::tests::every_language_loads_and_translates_known_strings` — each catalog parses and
  e.g. "Settings" is "Einstellungen" in German.
* `i18n::tests::translations_keep_the_placeholders` — every translation (and plural form) has
  the placeholders of its source.
* `i18n::tests::every_template_msgid_is_in_every_catalog` — each `sdm.pot` msgid exists in each
  catalog; untranslated ones are listed on stderr.
* `i18n::tests::plural_rules_match_the_catalog_headers` — the Rust plural rules equal the
  `Plural-Forms` expressions for n = 0…250, and plural entries have every form.
* `ui_tests::ui_suite` → `bundled_translations_switch_at_runtime` — the compiled-in Slint
  catalogs switch a live window to each language and back.

## Fonts and right-to-left

Measured with the software renderer (the one SDM ships), see ADR-0002 and the screenshots from
`language_snapshots`:

* **Latin, Cyrillic, Turkish:** Segoe UI Variable, no extra font.
* **Japanese:** falls back to the Windows Japanese UI font (Yu Gothic UI / Meiryo); complete.
* **Simplified Chinese:** the Japanese fallback misses some simplified characters, so a Chinese
  UI always loads Microsoft YaHei (`SLINT_FONT_PATH`, the same as Settings › Appearance ›
  "Chinese font…", about 18 MB of memory). The font can only be added when the window starts:
  after switching to Chinese at run time SDM says so in the status line and a few characters
  may be blank until the window is opened again.
* **Hindi (Devanagari):** the renderer's system-font fallback finds a Devanagari font (Nirmala UI on Windows 10/11); conjuncts and vowel signs are shaped correctly. No setting needed.
* **Arabic:** found through the same system-font fallback; letters are joined and each label
  runs right to left. Mixed runs follow bidi rules, so "6.5 MB/s" inside an Arabic label can
  show as "MB/s 6.5". **The layout is not mirrored**: Slint has no automatic RTL layout, so the
  navigation pane stays on the left, text stays left-aligned, icons sit left of their labels,
  progress bars fill from the left and the order of columns and buttons is the English one.
  A mirrored layout is future work (it needs `rtl`-aware variants of the three
  layouts and the dialogs).

Length: German, French, Russian and Hindi run up to 30–40 % longer than English. Labels elide
or wrap; the `language_snapshots` screenshots are the place to look for clipped text before a
release.
