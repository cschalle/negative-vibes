# Translating Negative Vibes

Both Cargo and Meson build the interface from `es.po` and `ca.po`.
The source language is English. `src/build.rs` reads singular UTF-8
messages and generates the lookup table and format macros. It skips
fuzzy and untranslated messages. The choice in Preferences takes effect
on the next launch and overrides the desktop locale.

- Use `tr("New Roll…")` for a label. Add the same `msgid` to both files.
- For interpolated text use `tr_format!("{count} selected", count = count)`.
  Keep named placeholders and numeric precision in each translation.
  Rust validates these formats when compiling the app.
- A few labels come from lists of choices. Review those lists when
  making changes. Automatic extraction alone will miss some keys.
  Keep the existing messages when updating the catalogues.
- Keep the launcher and AppStream translations in the templates in
  `data/`. Edit the corresponding Mallard page in `help/C`, `help/es`
  and `help/ca` together. Screenshots in the original manual are optional.

From the repository root, run

```sh
msgfmt --check --statistics -o /dev/null po/ca.po
msgfmt --check --statistics -o /dev/null po/es.po
cargo check --locked -p negative-vibes
```

To exercise the translated interface with sample frames, run the following
in a clean profile. Set `LANGUAGE=es` to repeat it in Spanish.

```sh
LANGUAGE=ca GTK_A11Y=none GSK_RENDERER=cairo GDK_BACKEND=x11 \
  xvfb-run -a dbus-run-session -- cargo test --locked -p negative-vibes \
  edit_selection_during_scan -- --ignored
```
