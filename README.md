# Wallify
A rust based wallpaper engine that uses ASCII render engine to display a live wallpaper

Characters are drawn on the CPU into shared memory at 12fps and shown on every monitor
as a desktop background layer. It needs a Wayland compositor with `wlr-layer-shell`
(KDE Plasma, Hyprland, Sway); GNOME is not supported.

## Run

```sh
cargo run --release
```

Press Ctrl+C to stop. Needs a monospace font that `fc-match` can find.

## Make your own wallpaper

Replace `rain()` in `src/render.rs`: it gets a column, row and tick and returns which
character to draw and how bright.
