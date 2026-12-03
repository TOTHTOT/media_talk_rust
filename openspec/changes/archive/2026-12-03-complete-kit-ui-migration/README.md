# complete-kit-ui-migration

Replace the remaining hand-written UI controls with Slint Kit native components, Lucide icons, and a native-key-event OSK path.

## Status

- Progress: 35/46 tasks complete.
- `KbTextField` adapter and `kb_text_field.slint` are deleted; every text field now uses `KitTextField` directly.
- `KeyboardCtx` lives in `keyboard_ctx.slint` with only collapsed/lift state.
- Settings cards use `KitSurface` + plain `VerticalLayout` instead of `KitCard` content layout; SIP media fields are split into `SipMediaCard`.
- Windows main-thread stack is raised to 8MB via `crates/media_talk_rust/build.rs` to avoid Slint layout recursion with many text fields.
- Windows verified with UIAutomation (no screenshots):
  - contacts fields `姓名` / `号码` are `KitTextField`, both 258×63;
  - all 4 saved contacts render, row buttons `拨打/编辑/删除` at y=420/472/524/576;
  - OSK keys expose as buttons: `q` 93×40, `a` 104×40, `退格` 104×40, `空格` 223×40, `完成` 156×40;
  - settings page opens; top fields `城市` / `和风 Key` expose 950×83.
- Build gates: `cargo fmt --check -p call-ui`, `cargo clippy -p call-ui --all-targets -- -D warnings`, `cargo test -p call-ui --lib` (84 passed).
- Deferred per user: RK3566 display verification (4.10 / 6.7 device half).
- Remaining: full Windows field sweep incl. password reveal (4.8/4.9), spacing cleanup (6.3), full-page regression (6.7), docs/archive/release scope (6.8 / 7.x).
