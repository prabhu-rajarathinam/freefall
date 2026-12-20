#!/usr/bin/env python3
"""Generate Freefall's Windows app icon: `assets/freefall.ico`.

Same artwork as the macOS AppIcon (`app/scripts/make_icon.swift`): the brand
Drop mark on a midnight rounded square, with the warm glow and the tilted
specular highlight. Rendered at 1024 px and downsampled to 256, 48, 32 and 16.

Dev-time only (needs Pillow); the app build does not run Python. The output is
committed, so this is only run when the artwork changes:

    python clients/windows-app/assets/make_icon.py [output.ico]

    --preview DIR   also write 16/32/48/256 preview PNGs into DIR
"""

from __future__ import annotations

import math
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

MASTER = 1024
SIZES = (256, 48, 32, 16)
LOW = 256  # resolution of the smooth gradient fields (resized up)


def rgb(hex_value: int) -> tuple[int, int, int]:
    return ((hex_value >> 16) & 0xFF, (hex_value >> 8) & 0xFF, hex_value & 0xFF)


def color_at(stops: list[tuple[float, tuple[int, int, int]]], t: float) -> tuple[float, float, float]:
    """Piecewise-linear colour at t in [0, 1]."""
    t = min(1.0, max(0.0, t))
    for (t0, c0), (t1, c1) in zip(stops, stops[1:]):
        if t <= t1:
            f = 0.0 if t1 == t0 else (t - t0) / (t1 - t0)
            return tuple(c0[i] + (c1[i] - c0[i]) * f for i in range(3))  # type: ignore[return-value]
    return tuple(float(v) for v in stops[-1][1])  # type: ignore[return-value]


def field_image(width: int, height: int, pixel) -> Image.Image:
    """An RGB image whose pixel (x, y) is `pixel(x, y)`."""
    img = Image.new("RGB", (width, height))
    img.putdata([pixel(x, y) for y in range(height) for x in range(width)])
    return img


def geometry() -> dict[str, float]:
    inset = MASTER * (100.0 / 1024.0)
    box = MASTER - 2 * inset
    return {"inset": inset, "box": box, "radius": box * 0.225}


def squircle_mask() -> Image.Image:
    g = geometry()
    mask = Image.new("L", (MASTER, MASTER), 0)
    x0 = g["inset"]
    ImageDraw.Draw(mask).rounded_rectangle(
        [x0, x0, MASTER - x0, MASTER - x0], radius=g["radius"], fill=255
    )
    return mask


def background() -> Image.Image:
    g = geometry()
    inset, box = g["inset"], g["box"]
    bg_stops = [(0.0, rgb(0x1C233B)), (0.55, rgb(0x12172A)), (1.0, rgb(0x0B0E1A))]
    glow = rgb(0xFF6233)
    glow_stops = [(0.0, 0.34), (0.45, 0.10), (1.0, 0.0)]
    cx = inset + box * (0.5 + 0.04)
    cy = inset + box * (0.5 + 0.06)
    radius = box * 0.58

    def pixel(x: int, y: int) -> tuple[int, int, int]:
        px = inset + (x + 0.5) * box / LOW
        py = inset + (y + 0.5) * box / LOW
        base = color_at(bg_stops, ((px - inset) + (py - inset)) / (2 * box))
        d = min(1.0, math.hypot(px - cx, py - cy) / radius)
        a = 0.0
        for (d0, a0), (d1, a1) in zip(glow_stops, glow_stops[1:]):
            if d <= d1:
                a = a0 + (a1 - a0) * (d - d0) / (d1 - d0)
                break
        return tuple(int(round(base[i] * (1 - a) + glow[i] * a)) for i in range(3))  # type: ignore[return-value]

    small = field_image(LOW, LOW, pixel)
    return small.resize((MASTER, MASTER), Image.Resampling.BICUBIC)


def drop_points(drop: dict[str, float]) -> list[tuple[float, float]]:
    """The official DropShape outline (28x28 box), as a closed polygon in
    top-left origin pixels."""
    ox, oy, k = drop["x"], drop["y"], drop["k"]

    def pt(x: float, y: float) -> tuple[float, float]:
        return (ox + x * k, oy + y * k)

    cx, cy, r = 16.0, 16.0, 9.0
    # Tangent points from the tip (3, 3) to the circle; the round part sweeps
    # through the right, bottom and left (increasing angle in y-down pixels).
    start = math.atan2(7.34 - cy, 18.43 - cx)
    end = math.atan2(18.43 - cy, 7.34 - cx)
    if end < start:
        end += 2 * math.pi
    steps = 180
    arc = [
        pt(cx + r * math.cos(start + (end - start) * i / steps), cy + r * math.sin(start + (end - start) * i / steps))
        for i in range(steps + 1)
    ]
    return [pt(3, 3), *arc]


def render_master() -> Image.Image:
    g = geometry()
    box = g["box"]
    drop_w = box * 0.72
    drop = {
        "w": drop_w,
        "k": drop_w / 28.0,
        "x": MASTER / 2 - drop_w * 0.50,
        "y": MASTER / 2 - drop_w * 0.50,
    }
    k = drop["k"]

    canvas = Image.new("RGBA", (MASTER, MASTER), (0, 0, 0, 0))
    squircle = squircle_mask()
    canvas.paste(background(), (0, 0), squircle)

    points = drop_points(drop)
    drop_mask = Image.new("L", (MASTER, MASTER), 0)
    ImageDraw.Draw(drop_mask).polygon(points, fill=255)

    # Soft warm shadow under the Drop (offset downward, blurred, #FF4514 42%).
    shifted = Image.new("L", (MASTER, MASTER), 0)
    shifted.paste(drop_mask, (0, int(round(MASTER * 0.02))))
    blur = shifted.filter(ImageFilter.GaussianBlur(MASTER * 0.030))
    shadow = Image.new("RGBA", (MASTER, MASTER), rgb(0xFF4514) + (0,))
    shadow.putalpha(blur.point(lambda v: int(v * 0.42)))
    canvas = Image.alpha_composite(canvas, shadow)

    # Drop fill: gradient from the tip (3, 3) to (23, 24) in drop space.
    a = (drop["x"] + 3 * k, drop["y"] + 3 * k)
    b = (drop["x"] + 23 * k, drop["y"] + 24 * k)
    dx, dy = b[0] - a[0], b[1] - a[1]
    length2 = dx * dx + dy * dy
    drop_stops = [(0.0, rgb(0xFF9666)), (0.52, rgb(0xFF6233)), (1.0, rgb(0xDF4216))]

    def drop_pixel(x: int, y: int) -> tuple[int, int, int]:
        px = drop["x"] + (x + 0.5) * drop_w / LOW
        py = drop["y"] + (y + 0.5) * drop_w / LOW
        t = ((px - a[0]) * dx + (py - a[1]) * dy) / length2
        return tuple(int(round(v)) for v in color_at(drop_stops, t))  # type: ignore[return-value]

    fill = field_image(LOW, LOW, drop_pixel).resize((MASTER, MASTER), Image.Resampling.BICUBIC).convert("RGBA")
    fill.putalpha(drop_mask)
    canvas = Image.alpha_composite(canvas, fill)

    # Tilted specular highlight ellipse, at 34% white.
    sc = (drop["x"] + 13.6 * k, drop["y"] + 13.8 * k)
    ea, eb = 4.2 * k, 2.4 * k
    c45 = math.cos(-math.pi / 4)

    def highlight_pixel(x: int, y: int) -> int:
        px = sc[0] + (x + 0.5 - 128) * (MASTER / 256)
        py = sc[1] + (y + 0.5 - 128) * (MASTER / 256)
        ddx, ddy = px - sc[0], py - sc[1]
        u = c45 * (ddx - ddy)
        v = c45 * (ddx + ddy)
        return 255 if (u / ea) ** 2 + (v / eb) ** 2 <= 1.0 else 0

    hl_small = Image.new("L", (256, 256))
    hl_small.putdata([highlight_pixel(x, y) for y in range(256) for x in range(256)])
    hl_mask = hl_small.resize((MASTER, MASTER), Image.Resampling.LANCZOS)
    # Only inside the Drop, as the mac icon's clip to the DropShape.
    hl_mask = Image.composite(hl_mask, Image.new("L", (MASTER, MASTER), 0), drop_mask)
    highlight = Image.new("RGBA", (MASTER, MASTER), (255, 255, 255, 0))
    highlight.putalpha(hl_mask.point(lambda v: int(v * 0.34)))
    canvas = Image.alpha_composite(canvas, highlight)

    # Crisp light edges: around the Drop and around the rounded square.
    edge = Image.new("L", (MASTER, MASTER), 0)
    ImageDraw.Draw(edge).line(points + [points[0]], fill=255, width=max(1, round(MASTER * 0.005)), joint="curve")
    rim = Image.new("RGBA", (MASTER, MASTER), (255, 255, 255, 0))
    rim.putalpha(edge.point(lambda v: int(v * 0.25)))
    canvas = Image.alpha_composite(canvas, rim)

    rim_mask = Image.new("L", (MASTER, MASTER), 0)
    x0 = g["inset"]
    ImageDraw.Draw(rim_mask).rounded_rectangle(
        [x0, x0, MASTER - x0, MASTER - x0],
        radius=g["radius"],
        outline=255,
        width=max(1, round(MASTER * 0.008)),
    )
    glass = Image.new("RGBA", (MASTER, MASTER), (255, 255, 255, 0))
    glass.putalpha(rim_mask.point(lambda v: int(v * 0.14)))
    canvas = Image.alpha_composite(canvas, glass)

    # Nothing outside the rounded square.
    alpha = canvas.getchannel("A")
    clipped = Image.composite(alpha, Image.new("L", (MASTER, MASTER), 0), squircle)
    canvas.putalpha(clipped)
    return canvas


def main(argv: list[str]) -> int:
    here = Path(__file__).resolve().parent
    out = here / "freefall.ico"
    preview: Path | None = None
    args = list(argv)
    if "--preview" in args:
        i = args.index("--preview")
        preview = Path(args[i + 1])
        del args[i : i + 2]
    if args:
        out = Path(args[0])

    master = render_master()
    frames = [master.resize((s, s), Image.Resampling.LANCZOS) for s in SIZES]
    frames[0].save(out, format="ICO", sizes=[(s, s) for s in SIZES], append_images=frames[1:])
    if preview is not None:
        preview.mkdir(parents=True, exist_ok=True)
        for size, frame in zip(SIZES, frames):
            frame.save(preview / f"freefall-{size}.png")
    print(f"wrote {out} ({out.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
