# Icon assets

`pomelo.svg` is the source icon. `pomelo.icns` is rendered from it and committed so that
macOS packaging needs no image tools (Homebrew no longer ships Intel bottles, so installing
ImageMagick on Intel runners means building it from source).

After changing `pomelo.svg`, regenerate `pomelo.icns` on a Mac with ImageMagick installed:

```sh
cd crates/pomelo/assets
ICONSET=$(mktemp -d)/Pomelo.iconset
mkdir -p "$ICONSET"
for pixels in 16 32 128 256 512; do
    for scale in 1 2; do
        size=$((pixels * scale)); suffix=""; [ "$scale" = 2 ] && suffix="@2x"
        magick -background none pomelo.svg -resize "${size}x${size}" -depth 8 -strip \
            -define png:compression-level=9 "PNG32:$ICONSET/icon_${pixels}x${pixels}${suffix}.png"
    done
done
iconutil -c icns "$ICONSET" -o pomelo.icns
```
