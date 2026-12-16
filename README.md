# imgview

fast, keyboard-friendly image viewer for Linux (Wayland and X11).

PNG/APNG, JPEG, GIF, WebP, AVIF, JPEG XL, SVG, TIFF, BMP, ICO,
TGA, PNM, QOI, DDS, OpenEXR, Radiance HDR. Embedded ICC colour profiles are
converted to sRGB. Very large JPEGs are decoded at 1/2-1/8 scale when that
still covers your screen, and at full resolution once you zoom in past it.

## Build

    cargo build --release      # needs dav1d and libjpeg-turbo (pacman -S dav1d libjpeg-turbo)

Optional features (both on by default):

    cargo build --release --no-default-features                       # neither
    cargo build --release --no-default-features --features svg
    cargo build --release --no-default-features --features turbojpeg 

- `svg`: SVG/SVGZ via resvg.
- `turbojpeg`: JPEG via the system libjpeg-turbo (faster, reduced-scale
  decoding). Without it JPEGs use the pure-Rust zune-jpeg.

The build also writes `target/release/imgview.desktop`, listing exactly the
image types that build can open.

## Releases

Prebuilt x86_64 Linux binaries are attached to each GitHub release. They are
built on Arch Linux and link against the system `dav1d` and `libjpeg-turbo`
(3.0 or newer), so they suit Arch and other rolling distributions; elsewhere,
build from source.

CI (`.github/workflows/ci.yml`) runs clippy, build and tests for default and
no-default features on every push to `master` and every pull request. To
publish a release, bump `version` in `Cargo.toml`, commit, then push a
matching tag:

    git tag v0.1.0 && git push origin v0.1.0

`.github/workflows/release.yml` checks the tag matches the version, builds,
and attaches `imgview-<tag>-x86_64-linux.tar.gz` (binary, `.desktop` file,
README) plus a SHA-256 checksum. Tags with a `-` (e.g. `v0.2.0-rc1`) are
marked as pre-releases.

## Install (optional)

    install -Dm755 target/release/imgview ~/.local/bin/imgview
    install -Dm644 target/release/imgview.desktop ~/.local/share/applications/imgview.desktop
    xdg-mime default imgview.desktop image/png image/jpeg image/gif image/webp image/avif image/jxl

The `.desktop` file runs `imgview` from `PATH`. Skip the `xdg-mime` line to
install it without making it the default viewer.

## Usage

    imgview photo.jpg                   # opens it, browse the rest of its folder
    imgview ~/Pictures                  # browse a folder
    imgview a.png b.gif                 # just these files
    imgview --slideshow=5 ~/Pictures    # start a slideshow, 5 s per image

| Key / mouse                      | Action                  |
|----------------------------------|-------------------------|
| ← → / Space Backspace / PgUp PgDn | previous / next        |
| Home / End                       | first / last            |
| scroll, `+` `-`                  | zoom (at cursor)        |
| drag                             | pan                     |
| `0` / `1`                        | fit / actual size       |
| `r` / `R`                        | rotate right / left     |
| `m` / `M`                        | mirror / flip vertically |
| `s`                              | slideshow (crossfades)  |
| `[` / `]`                        | slideshow slower / faster |
| `f`, F11                         | fullscreen              |
| `p`                              | pause animation         |
| `i`                              | toggle info bar         |
| `q`, Esc                         | quit                    |

The window opens at the image's size, capped to the monitor, and follows each
image as you browse (not during slideshows, or when maximized/fullscreen).
Tiling compositors override window sizes; add a float rule for app id
`imgview` if you want this there.

## Theme

Colours come from `~/.config/imgview/theme.toml` (`$XDG_CONFIG_HOME` is
honoured). Every key is optional; these are the defaults:

```toml
background     = "#1a1a1a"   # behind the image, and under transparent pixels
bar_background = "#111111"   # info bar
bar_border     = "#2a2a2a"   # line above the info bar
text           = "#e6e6e6"   # image count and metadata
text_dim       = "#8a8a8a"   # controls hint
```

Colours are `#rrggbb`, in double or single quotes; `#rrggbbaa` is accepted
and the alpha ignored. `[section]` headers and comments are ignored.

Running viewers re-read it on `SIGUSR1`, so a theme generator can write the
file and then recolour open windows with `pkill -USR1 -x imgview`.
