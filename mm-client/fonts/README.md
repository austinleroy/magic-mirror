# Fonts

`JetBrainsMono-Thin.ttf` is [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) v2.304 Thin, licensed under the SIL Open Font License 1.1 (see [`LICENSES/OFL-1.1.txt`](../../LICENSES/OFL-1.1.txt)). It's embedded in the client and used for the overlay.

It's trimmed to the characters imgui renders by default (U+0020–U+00FF), with hinting and OpenType layout tables removed (imgui's rasterizer ignores them). That brings it down from 264 KB to 16 KB. To regenerate it, run [`pyftsubset`](https://fonttools.readthedocs.io/en/latest/subset/) from fonttools on `fonts/ttf/JetBrainsMono-Thin.ttf` from the release zip:

```
pyftsubset JetBrainsMono-Thin.ttf \
    --unicodes='U+0020-007E,U+00A0-00FF' \
    --layout-features='' \
    --no-hinting \
    --name-IDs='*' \
    --name-languages='*' \
    --output-file=JetBrainsMono-Thin.ttf
```

If you add glyph ranges to the imgui font config, include those ranges in `--unicodes` too.
