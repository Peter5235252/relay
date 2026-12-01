#!/bin/sh
# Regenerates the tray icon PNGs from the scalable app icon. Needs rsvg-convert
# (librsvg). Run from this directory:  sh generate.sh
set -eu
SVG=../hicolor/scalable/apps/io.github.csemanpeter.Relay.svg
# macOS menu bar template image: 22 px and 44 px (@2x), black glyph with alpha.
rsvg-convert -w 22 -h 22 relay-tray-template.svg -o relay-tray-template.png
rsvg-convert -w 44 -h 44 relay-tray-template.svg -o relay-tray-template@2x.png
# Linux StatusNotifierItem pixmap; the 32 px and 48 px sizes come from ../hicolor.
rsvg-convert -w 22 -h 22 "$SVG" -o relay-tray-22.png
