# Translations

The `msgid`s are in **English**, the project's source language. The interface
currently ships in 29 languages; every catalog lives in this directory and is
handled with standard gettext tooling.

## Refreshing the template (`.pot`)

```sh
./po/update-pot.sh
```

`xgettext --language=C` chokes on Rust lifetimes (`'static` reads as an
unterminated character constant), so the extraction is done by `extract.py`,
which understands the `tr!`/`tr_n!` macros. The script also normalizes the
source references to relative paths: translation tooling tends to record
absolute ones, which would put a developer's home directory into every
committed catalog.

The `.desktop` and AppStream files stay out of the template:
they carry their translations inline (`Comment[pt_BR]`, `xml:lang="pt_BR"`),
which is the usual AppStream convention.

## Adding a language

```sh
msginit --locale=ca --input=po/bignetscreen.pot --output=po/ca.po
echo ca >> po/LINGUAS
```

## Compiling and installing

`make locale` compiles the catalogs into `build/locale`, and `make install` copies
them to `<prefix>/share/locale/<lang>/LC_MESSAGES/bignetscreen.mo`.

To see a language in the window without installing it, start the service as the
[developer guide](../docs/development.md#build-and-run-from-a-checkout) shows, then:

```sh
LANGUAGE=ca make run
```

## Two things worth checking after a bulk translation

1. **No `fuzzy` markers in the languages you translated.** gettext ignores a message flagged `fuzzy`, and a
   `fuzzy` *header* makes it ignore the catalog's metadata entirely, so the
   catalog looks as if it had no project name at all.
   `msgfmt --check --statistics` reports both. A changed English sentence turns
   `fuzzy` in all the catalogs: translate the languages you know and leave the
   others marked. The window shows those in English until the maintainers
   translate them, before a release.
2. **Relative source references.** Run `./po/update-pot.sh` once before
   committing; it strips absolute paths.

New languages start from `po/bignetscreen.pot`.
