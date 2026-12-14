# Translations

Foundling's window speaks English, German, French, Spanish and Dutch. It
picks the language in this order: `FOUNDLING_LANG` (e.g. `FOUNDLING_LANG=de`,
for testing and screenshots), then the saved `lang` preference in `settings.txt`
(changed live from **About Foundling**), then the system's preferred language
(on Linux `LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG`; on Windows and macOS
the system's preferred languages), falling back to English.

Everything is built into the program: no files are needed at run time.

## Where the texts are

```
crates/foundling-gui/po/foundling-gui.pot                 the template: every text, in English
crates/foundling-gui/po/<lang>/LC_MESSAGES/foundling-gui.po  one language
```

The `.po` files are ordinary gettext files: any PO editor (Poedit, Lokalize,
Gtranslator, Weblate) works with them.

- **The `.slint` files** mark texts with `@tr("…")`. Slint builds the
  translations in (`with_bundled_translations` in `build.rs`). Their
  placeholders are `{}` (filled in order), `{0}`, `{1}` and, in plurals,
  `{n}`. Keep every `{}`.
- **The Rust side** (`src/*.rs`) uses `tr("…")`, `trf("… {name} …", …)` and
  `trn("{n} file", "{n} files", n, …)` from `src/tr.rs`. `build.rs` turns
  the same `.po` files into tables. Placeholders are named (`{target}`,
  `{size}`, `{n}`): put them where the sentence needs them; one that the
  sentence doesn't need can be left out. `{n}` is the count, already
  written the local way (1.204 in German).
- No drive word is ever put into a sentence. Sentences about the drive
  come in one version per kind ("Protect the card", "Protect the stick",
  "Protect the drive", sometimes also "the SSD" or "the disk image"):
  translate each as a whole sentence, with the article, gender and case it
  needs. In the code, `format::Noun` picks the version
  (`noun.pick(tr("… card …"), tr("… stick …"), tr("… drive …"))`); a test
  in `po.rs` fails if a text has a `{word}` placeholder again.
- Plurals use the language's own rule (`Plural-Forms` in the header). The
  supported rules are `n != 1`, `n > 1` and `0`; another rule needs a new
  `PluralRule` in `src/tr.rs` and a line in `plural_rule` in `build.rs`.
- How numbers are written (thousands separator, decimal comma) is set per
  language in `number_marks` in `src/tr.rs`.

Not translated, on purpose: the run's log and the **Get help** summary
(people who help read them in the community chat).

### Texts from the search

The engine and the session don't know the window's language, so they never
send sentences. They send a `Message` (`crates/foundling-api/src/message.rs`):
which sentence, with its numbers, sizes, drive kind and names as arguments.
`src/text.rs` turns each one into the window's language with `tr`, `trf` and
`trn`, so those texts are in the template like any other. A few things to
know when translating them:

- Sentences about a kind of drive come in one version per kind ("This
  doesn't look like the same memory card / USB stick / disk image / drive as
  last time…"), as everywhere else in the window.
- Counts (`{n}`) have plural forms: "{n} small area had to be replaced…".
- `{what}` is the list of kinds of files the person cares about, already in
  your language ("photos and videos"); `{headline}` is a short sentence
  without its final period; `{file}`, `{missing}` and `{scheme}` are names
  (a file, "BitLocker") and stay as they are (other `text.rs` placeholders
  include `{advice}`, `{digits}`, `{group}`, `{needed}`, `{percent}`; `{fs}`
  is used in `view.rs` and `help.rs`).
- The command line still speaks English: `Message::english()` is its
  wording, and the window's English can be a little different.

Adding a message means a variant in `message.rs` with its English, an arm in
`text.rs` (the build fails without one), an arm in `index()` and incrementing
`VARIANTS` in `text.rs`, and a sample in `text.rs`'s `every_message` (a test
checks every variant has one and that German has every text it uses), then the
steps below.

## Adding a language

Say Italian (`it`; use `pt_BR` for a regional variant):

```sh
cd crates/foundling-gui/po
mkdir -p it/LC_MESSAGES
msginit --no-translator --locale=it --input=foundling-gui.pot \
        --output-file=it/LC_MESSAGES/foundling-gui.po
```

Check the `Plural-Forms` line `msginit` wrote, translate every entry
(keeping the placeholders), then:

```sh
msgfmt --check --statistics -o /dev/null it/LC_MESSAGES/foundling-gui.po
cargo test -p foundling-gui po::      # every text translated, placeholders right
```

If the language writes numbers differently, add it to `number_marks` in
`src/tr.rs`. `build.rs` and Slint automatically pick up every folder in `po/`,
but to expose the language in the **About** switcher and macOS metadata also
add it to:

- `crates/foundling-gui/src/app.rs` (`"set-lang"` and `lang_idx` matches)
- `crates/foundling-gui/ui/app.slint` (the `Seg` buttons in the About sheet)
- `packaging/macos/Info.plist` (`CFBundleLocalizations`)

## After changing texts in the code

```sh
FOUNDLING_UPDATE_POT=1 cargo test -p foundling-gui po::   # rewrites foundling-gui.pot (unwrapped)
cd crates/foundling-gui/po
for po in */LC_MESSAGES/foundling-gui.po; do
    msgmerge --update --backup=none --no-fuzzy-matching "$po" foundling-gui.pot
    msgattrib --no-obsolete -o "$po" "$po"                # drop texts no longer used
done
```

Keep standard 79-column gettext wrapping on the `.po` files (omit `--no-wrap`)
so diffs stay small; `foundling-gui.pot` itself is written unwrapped by `po.rs`.

`cargo test -p foundling-gui po::` then lists every text a language is
missing. Until one is translated, that text shows in English.

Tone: plain, friendly everyday words, short sentences, the same calm voice
as the English. German uses *du*, Dutch *je*, Spanish *tú*, French *vous*.
