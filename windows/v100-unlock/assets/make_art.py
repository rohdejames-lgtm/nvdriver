"""Renders the V100 PCIe card art used by RunV100.

    python3 make_art.py        (needs Pillow and numpy)

Writes:
  card.png          large render (README / preview)
  runv100.ico       application icon, 16..256 px
  header@1x.bgra    header logo for the window, premultiplied BGRA, 96 dpi
  header@2x.bgra    the same at 192 dpi
Original artwork drawn from primitives; no photos or vendor logos.
"""
import io
import struct

import numpy as np
from PIL import Image, ImageDraw, ImageFilter, ImageFont

BOLD = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"
rng = np.random.default_rng(7)

W, H = 2000, 720          # front face (card length x height), from the photo
T = 250                   # top edge depth (dual slot)
GOLD_TOP, GOLD_BOTTOM = (246, 230, 192), (205, 184, 138)


def brushed(w, h, top, bottom, streak=10.0):
    """Brushed metal: vertical colour gradient plus horizontal streaks."""
    t = np.linspace(0, 1, h)[:, None, None]
    base = np.array(top)[None, None, :] * (1 - t) + np.array(bottom)[None, None, :] * t
    noise = rng.normal(0, 1, (h, w // 8 + 2))
    noise = np.repeat(noise, 8, axis=1)[:, :w]
    img = Image.fromarray(((noise + 3) * 40).clip(0, 255).astype(np.uint8))
    noise = np.asarray(img.filter(ImageFilter.BoxBlur(12)).resize((w, h)), dtype=float) / 40 - 3
    rgb = base + noise[:, :, None] * streak
    return Image.fromarray(rgb.clip(0, 255).astype(np.uint8), "RGB").convert("RGBA")


def matte(w, h, level, grain=5.0):
    """Black textured plastic, slightly lighter at the top."""
    t = np.linspace(1.15, 0.85, h)[:, None]
    g = level * t + rng.normal(0, grain, (h, w))
    g = np.asarray(Image.fromarray(g.clip(0, 255).astype(np.uint8)).filter(ImageFilter.GaussianBlur(1.2)), float)
    rgb = np.dstack([g, g, g * 1.04])
    return Image.fromarray(rgb.clip(0, 255).astype(np.uint8), "RGB").convert("RGBA")


def paste_poly(dst, src, poly):
    mask = Image.new("L", dst.size, 0)
    ImageDraw.Draw(mask).polygon(poly, fill=255)
    dst.paste(src, (0, 0), mask)


def side_face():
    face = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    body = matte(W, H, 30)
    mask = Image.new("L", (W, H), 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, W - 1, H - 1), radius=26, fill=255)
    face.paste(body, (0, 0), mask)
    d = ImageDraw.Draw(face)

    # smoked window over the fin stack
    wx0, wy0, wx1, wy1 = 178, 170, 1824, 545
    win = matte(wx1 - wx0, wy1 - wy0, 26, grain=3)
    wd = ImageDraw.Draw(win)
    for y in range(8, wy1 - wy0, 30):            # fins seen through the glass
        wd.line((0, y, wx1 - wx0, y), fill=(58, 60, 64, 255), width=3)
        wd.line((0, y + 3, wx1 - wx0, y + 3), fill=(14, 14, 16, 255), width=2)
    for x0, x1 in ((190, 230), (880, 902), (1060, 1090)):   # heat-pipe bridges
        wd.rectangle((x0, 0, x1, wy1 - wy0), fill=(16, 16, 18, 255))
        for y in range(18, wy1 - wy0, 42):
            wd.ellipse((x0 + 6, y, x0 + 16, y + 10), fill=(110, 40, 34, 255))
    face.alpha_composite(win, (wx0, wy0))
    gloss = Image.new("L", (W, H), 0)
    ImageDraw.Draw(gloss).polygon([(wx0, wy0), (wx0 + 900, wy0), (wx0 + 500, wy1), (wx0, wy1)], fill=26)
    ImageDraw.Draw(gloss).polygon([(wx1 - 260, wy0), (wx1 - 120, wy0), (wx1 - 380, wy1), (wx1 - 520, wy1)], fill=55)
    gloss = gloss.filter(ImageFilter.GaussianBlur(30))
    face.paste((255, 255, 255, 255), (0, 0), gloss)
    d.rectangle((wx0, wy0, wx1, wy1), outline=(70, 72, 76, 255), width=4)

    # raised frame around the window, with the angled shoulders
    frame = (48, 49, 52, 255)
    for poly in (
        [(350, 150), (600, 150), (640, 190), (1360, 190), (1400, 150), (1650, 150), (1700, 210), (300, 210)],
        [(300, 505), (1700, 505), (1650, 570), (1400, 570), (1360, 530), (640, 530), (600, 570), (350, 570)],
    ):
        d.polygon(poly, fill=frame)
        d.line(poly[:2], fill=(84, 86, 90, 255), width=3)

    # champagne plates, top and bottom
    top_plate = [(465, 0), (1540, 0), (1540, 95), (1420, 170), (585, 170), (465, 95)]
    bottom_plate = [(585, 548), (1420, 548), (1540, 625), (1540, H - 22), (465, H - 22), (465, 625)]
    paste_poly(face, brushed(W, H, GOLD_TOP, GOLD_BOTTOM, streak=5), top_plate)
    paste_poly(face, brushed(W, H, GOLD_BOTTOM, GOLD_TOP, streak=5), bottom_plate)
    d.line(top_plate[2:] + [top_plate[0]], fill=(150, 130, 92, 255), width=4)
    d.line([bottom_plate[-1]] + bottom_plate[:3], fill=(255, 246, 222, 255), width=4)

    # corner chamfers and screws
    for poly in ([(250, 0), (465, 0), (465, 40), (300, 40)], [(1540, 0), (1760, 0), (1700, 40), (1540, 40)]):
        d.polygon(poly, fill=(14, 14, 15, 255))
    for x, y in ((445, 140), (1558, 140), (445, 568), (1558, 568)):
        d.ellipse((x - 20, y - 20, x + 20, y + 20), fill=(20, 20, 22, 255))
        d.ellipse((x - 13, y - 13, x + 13, y + 13), fill=(62, 63, 66, 255))
        d.line((x - 8, y - 8, x + 8, y + 8), fill=(20, 20, 22, 255), width=4)

    # end panels: TESLA on the bracket end, glossy cap on the exhaust end
    d.rectangle((50, 170, 170, 545), fill=(12, 12, 13, 255))
    label = Image.new("RGBA", (360, 120), (0, 0, 0, 0))
    ImageDraw.Draw(label).text((180, 60), "TESLA", font=ImageFont.truetype(BOLD, 92),
                               fill=(236, 214, 168, 255), anchor="mm")
    label = label.rotate(90, expand=True)
    face.alpha_composite(label, (50, 178))
    d.rectangle((1830, 170, 1980, 545), fill=(14, 14, 15, 255))
    cap = Image.new("L", (W, H), 0)
    ImageDraw.Draw(cap).ellipse((1700, 150, 1960, 560), fill=45)
    face.paste((255, 255, 255, 255), (0, 0), cap.filter(ImageFilter.GaussianBlur(25)))
    face.putalpha(mask)
    return face


def fingers():
    g = Image.new("RGBA", (W, 70), (0, 0, 0, 0))
    d = ImageDraw.Draw(g)
    d.rectangle((60, 0, 160, 34), fill=(16, 16, 18, 255))          # bracket tab
    d.rectangle((300, 0, 340, 24), fill=(214, 120, 40, 255))        # orange latch pads
    d.rectangle((1030, 0, 1110, 24), fill=(214, 120, 40, 255))
    d.rectangle((380, 0, 1020, 66), fill=(18, 20, 18, 255))
    for x in range(390, 1012, 13):
        if 560 < x < 590:
            continue  # key notch
        d.rectangle((x, 10, x + 8, 64), fill=(212, 170, 72, 255))
        d.line((x, 10, x, 64), fill=(246, 214, 130, 255), width=2)
    return g


def top_face():
    top = matte(W, T, 34)
    d = ImageDraw.Draw(top)
    # exhaust and intake grilles at both ends, fins visible
    for x0, x1 in ((40, 300), (1700, 1960)):
        d.rectangle((x0, 40, x1, T - 40), fill=(10, 10, 11, 255))
        for x in range(x0 + 6, x1 - 6, 12):
            d.rectangle((x, 44, x + 5, T - 44), fill=(120, 122, 126, 255))
    paste_poly(top, brushed(W, T, GOLD_BOTTOM, GOLD_TOP, streak=4), [(465, 0), (1540, 0), (1540, T), (465, T)])
    d.rectangle((0, T - 10, W, T), fill=(70, 72, 76, 255))
    return top


def bracket(h):
    b = Image.new("RGBA", (70, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(b)
    d.rectangle((0, 0, 70, h), fill=(186, 190, 196, 255))
    d.rectangle((0, 0, 8, h), fill=(230, 233, 238, 255))
    for y in range(40, h - 60, 40):
        d.rounded_rectangle((22, y, 50, y + 24), radius=10, fill=(60, 62, 66, 255))
    return b


def coeffs(dst, src):
    """PIL perspective coefficients mapping output (dst) points to input (src)."""
    a, b = [], []
    for (x, y), (u, v) in zip(dst, src):
        a.append([x, y, 1, 0, 0, 0, -u * x, -u * y]); b.append(u)
        a.append([0, 0, 0, x, y, 1, -v * x, -v * y]); b.append(v)
    return np.linalg.solve(np.array(a, float), np.array(b, float)).tolist()


def warp(img, quad, size):
    w, h = img.size
    c = coeffs(quad, [(0, 0), (w, 0), (w, h), (0, h)])
    return img.transform(size, Image.PERSPECTIVE, c, Image.BICUBIC)


def render(size=(2400, 1500)):
    cw, ch = size
    side = side_face()
    full = Image.new("RGBA", (W, H + 64), (0, 0, 0, 0))
    full.paste(side, (0, 0))
    fg = fingers()
    full.alpha_composite(fg, (0, H - 6))
    # 3/4 view: card recedes to the right, top face visible above
    sx, sy = 140, 520
    L, dx, dy = 2080, 0, 0
    near_h, far_h = 820, 560
    rise = 300
    side_q = [(sx, sy), (sx + L, sy - rise), (sx + L, sy - rise + far_h), (sx, sy + near_h)]
    depth = (150, -210)
    top_q = [(sx + depth[0], sy + depth[1]), (sx + L + depth[0] * 0.7, sy - rise + depth[1] * 0.7),
             (sx + L, sy - rise), (sx, sy)]
    canvas = Image.new("RGBA", size, (0, 0, 0, 0))
    # soft shadow
    sh = Image.new("L", size, 0)
    ImageDraw.Draw(sh).polygon([(sx + 40, sy + near_h + 40), (sx + L + 60, sy - rise + far_h + 30),
                                (sx + L + 160, sy - rise + far_h + 90), (sx + 120, sy + near_h + 120)], fill=150)
    sh = sh.filter(ImageFilter.GaussianBlur(40))
    canvas.paste((0, 0, 0, 255), (0, 0), sh)
    canvas.alpha_composite(warp(top_face(), top_q, size))
    canvas.alpha_composite(warp(full, [side_q[0], side_q[1], (side_q[2][0], side_q[2][1] + far_h * 64 / H),
                                        (side_q[3][0], side_q[3][1] + near_h * 64 / H)], size))
    # bracket at the near end
    bq = [(sx - 60, sy - 120), (sx, sy - 70), (sx, sy + near_h + 70), (sx - 60, sy + near_h + 10)]
    canvas.alpha_composite(warp(bracket(900), bq, size))
    # specular sweep across the shroud
    glow = Image.new("L", size, 0)
    ImageDraw.Draw(glow).polygon([(sx + 500, 0), (sx + 800, 0), (sx + 300, ch), (sx + 0, ch)], fill=30)
    glow = glow.filter(ImageFilter.GaussianBlur(90))
    alpha = canvas.getchannel("A")
    glow = Image.fromarray((np.asarray(glow, float) * np.asarray(alpha, float) / 255).astype(np.uint8))
    canvas.paste((255, 255, 255, 255), (0, 0), glow)
    canvas.putalpha(alpha)
    return canvas.crop(canvas.getbbox())


def fit(img, w, h, pad=0.04):
    """Scale img into a w x h transparent box, centred."""
    box = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    iw, ih = img.size
    s = min(w * (1 - 2 * pad) / iw, h * (1 - 2 * pad) / ih)
    small = img.resize((max(1, round(iw * s)), max(1, round(ih * s))), Image.LANCZOS)
    if w <= 48:
        small = small.filter(ImageFilter.UnsharpMask(radius=1, percent=80, threshold=1))
    box.alpha_composite(small, ((w - small.width) // 2, (h - small.height) // 2))
    return box


def icon_art(card):
    """The card stood diagonally, so it fills a square icon."""
    tilted = card.rotate(24, resample=Image.BICUBIC, expand=True)
    return tilted.crop(tilted.getbbox())


def header_art(card, w, h):
    """The card on a soft warm glow, for the window's dark header."""
    glow = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    a = Image.new("L", (w, h), 0)
    ImageDraw.Draw(a).ellipse((w * 0.22, h * 0.30, w * 0.78, h * 0.80), fill=110)
    glow.putalpha(a.filter(ImageFilter.GaussianBlur(w * 0.07)))
    tint = Image.new("RGBA", (w, h), (201, 168, 106, 255))
    tint.putalpha(glow.getchannel("A"))
    out = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    out.alpha_composite(tint)
    out.alpha_composite(fit(card, w, h, pad=0.02))
    return out


def write_ico(img, path):
    sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
    blobs = []
    for n in sizes:
        b = io.BytesIO()
        fit(img, n, n, pad=0.0).save(b, "PNG")
        blobs.append(b.getvalue())
    out = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    for n, blob in zip(sizes, blobs):
        out += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(blob), offset)
        offset += len(blob)
    open(path, "wb").write(out + b"".join(blobs))


def write_bgra(img, path):
    """Premultiplied BGRA rows, top-down, preceded by u32 width and height."""
    a = np.asarray(img, float)
    rgb = a[:, :, :3] * a[:, :, 3:4] / 255
    bgra = np.dstack([rgb[:, :, 2], rgb[:, :, 1], rgb[:, :, 0], a[:, :, 3]]).round().astype(np.uint8)
    open(path, "wb").write(struct.pack("<II", img.width, img.height) + bgra.tobytes())


if __name__ == "__main__":
    card = render()
    card.save("card.png")
    write_ico(icon_art(card), "runv100.ico")
    for scale in (1, 2):
        write_bgra(header_art(card, 190 * scale, 104 * scale), f"header@{scale}x.bgra")
