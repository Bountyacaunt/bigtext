# Vendored crates

## winit 0.30.13 (`vendor/winit`)

The published [winit 0.30.13](https://crates.io/crates/winit/0.30.13) (upstream commit
`e9809ef`, see `winit/.cargo_vcs_info.json`) with one macOS fix, used through
`[patch.crates-io]` in the root `Cargo.toml`. Licence: Apache-2.0 (`winit/LICENSE`).

### Why

On macOS, Chinese and Japanese input methods such as Sogou and WeChat insert some text without
composing it first: in Chinese mode the `.` key inserts `。`, Shift+1 inserts `！`, and so on
([#37](https://github.com/Erkinbek/bigtext/issues/37)). winit 0.30.13 accepts text from the
input method (`insertText:`) only while there is marked text, so it dropped `。` and passed the
key itself on: BigText got `.`. This is winit's
[#3925](https://github.com/rust-windowing/winit/issues/3925). Its fix
([#4651](https://github.com/rust-windowing/winit/pull/4651)) is only in winit 0.31; the backport
to 0.30 ([#4650](https://github.com/rust-windowing/winit/pull/4650)) is not merged, and egui
0.36 to 0.38 use winit 0.30.

### What differs from the published crate

Only `winit/src/platform_impl/macos/view.rs` and one line of `winit/Cargo.toml`; every change in
`view.rs` is marked `BigText (#37)`.

1. From winit PR #4650: `setMarkedText:` sets `pending_commit`, and `insertText:` commits when it
   is set, even if the input method cleared its marked text first.
   `validAttributesForMarkedText` returns the underline and clause-segment attributes, because
   some input methods (LogInput) do not compose when the list is empty. That needs the
   `NSAttributedString` feature of `objc2-app-kit`, the line added to `Cargo.toml`.
2. Ours: inside `keyDown:`, text from `insertText:` that ends no composition is committed when it
   differs from the key's own characters (`。` for `.`), or when the state is already
   `Committed` (an earlier commit by the same key, or a candidate clicked with the mouse just
   before it; with change 1 alone, that text was lost). `keyDown:` then sends no key event for
   that key, as for every commit. Text equal to the
   key's characters (plain typing, a Russian layout) stays a key event, as before; winit's
   maintainers rejected fixes that turned all typing into commits. If the input method was
   still marked disabled, `Ime::Enabled` is sent first.

Windows and Linux code is unchanged.

### When to drop it

When eframe moves to a winit with the fix (0.31 or a 0.30.x release with #4650): remove
`vendor/winit` and the `[patch.crates-io]` section, run `cargo update -p winit`, and check that
Sogou or WeChat punctuation still works on macOS (#37). Until then, a winit update in
`Cargo.lock` needs this copy updated by hand: copy the new release here and make the same
changes.

`[patch]` applies to this repository's builds (the release files, Scoop, Homebrew). A
`cargo install bigtext` from crates.io builds with the published winit and does not get the
fix.
