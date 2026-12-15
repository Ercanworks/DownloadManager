"""Download Manager icon: an arrow dropping into an open box (tile-less, Fluent style)."""
import math
from PIL import Image, ImageDraw, ImageFilter, ImageChops, ImageFont

S = 4096
k = S / 1024


def blank():
    return Image.new("L", (S, S), 0)


def P(*xy):
    return [v * k for v in xy]


def solid(c):
    return Image.new("RGBA", (S, S), c)


def grad(c1, c2, y0=0, y1=1024, x_tilt=0.0):
    """Vertical gradient between y0..y1 (1024 space), optionally tilted toward x."""
    small = Image.new("RGBA", (256, 256))
    for y in range(256):
        for x in range(256):
            yy = y * 4 + x_tilt * (x * 4 - 512)
            t = min(max((yy - y0) / (y1 - y0), 0), 1)
            small.putpixel((x, y), tuple(round(p + (q - p) * t) for p, q in zip(c1, c2)))
    return small.resize((S, S), Image.BICUBIC)


def soften(m, px):
    return m.filter(ImageFilter.GaussianBlur(px * k)).point(lambda v: 255 if v > 127 else 0)


def poly(points, round_px=0):
    m = blank()
    ImageDraw.Draw(m).polygon(P(*[c for p in points for c in p]), fill=255)
    return soften(m, round_px) if round_px else m


def rrect(x0, y0, x1, y1, r):
    m = blank()
    ImageDraw.Draw(m).rounded_rectangle(P(x0, y0, x1, y1), radius=r * k, fill=255)
    return m


def arrow(cx, top, bottom, shaft_w, head_w, head_h, round_px=18):
    m = blank()
    d = ImageDraw.Draw(m)
    d.rectangle(P(cx - shaft_w / 2, top, cx + shaft_w / 2, bottom - head_h + 2), fill=255)
    d.polygon(P(cx - head_w / 2, bottom - head_h, cx + head_w / 2, bottom - head_h, cx, bottom), fill=255)
    return soften(m, round_px)


def chevron(cx, y, half_w, h, thick, round_px=14):
    """Filled chevron pointing down: outer V minus inner V shifted up."""
    outer = poly([(cx - half_w, y), (cx, y + h), (cx + half_w, y), (cx + half_w, y + thick),
                  (cx, y + h + thick), (cx - half_w, y + thick)])
    return soften(outer, round_px)


def shadow(img, m, dy=14, blur=22, alpha=0.30, color=(12, 14, 40, 255), clip=None):
    s = ImageChops.offset(m, 0, round(dy * k)).filter(ImageFilter.GaussianBlur(blur * k)).point(lambda v: v * alpha)
    if clip is not None:
        s = ImageChops.multiply(s, clip)
    img.paste(solid(color), (0, 0), s)


def highlight(img, m, strength=0.35):
    """Fluent-style soft sheen on the top edge of a shape."""
    inner = ImageChops.offset(m, 0, round(10 * k))
    rim = ImageChops.subtract(m, inner).filter(ImageFilter.GaussianBlur(3 * k)).point(lambda v: v * strength)
    img.paste(solid((255, 255, 255, 255)), (0, 0), ImageChops.multiply(rim, m))


ARROW = ((150, 162, 255, 255), (88, 100, 220, 255))
DEEP = ((84, 96, 210, 255), (46, 54, 150, 255))


# J — Open parcel with the arrow going in (isometric, no tile)
def concept_j():
    img = Image.new("RGBA", (S, S), 0)
    T, R, B, L = (512, 420), (820, 580), (512, 740), (204, 580)
    h = 180
    R2, B2, L2 = (R[0], R[1] + h), (B[0], B[1] + h), (L[0], L[1] + h)
    inside = poly([T, R, B, L], 6)
    left = poly([L, B, B2, L2], 6)
    right = poly([B, R, R2, B2], 6)
    body = ImageChops.lighter(ImageChops.lighter(inside, left), right)
    a = arrow(512, 70, 660, 160, 420, 220)
    shadow(img, body, dy=24, blur=34, alpha=0.35)
    img.paste(grad((22, 24, 56, 255), (52, 58, 130, 255), 420, 740), (0, 0), inside)
    img.paste(grad(*ARROW, 70, 660), (0, 0), a)
    highlight(img, a)
    img.paste(grad((132, 144, 250, 255), (92, 104, 214, 255), 580, 920), (0, 0), left)
    img.paste(grad((80, 90, 196, 255), (52, 60, 150, 255), 580, 920), (0, 0), right)
    rim = blank()
    ImageDraw.Draw(rim).line(P(*L, *B, *R), fill=255, width=round(12 * k), joint="curve")
    img.paste(solid((190, 198, 255, 255)), (0, 0), rim)
    return img



if __name__ == "__main__":
    # Writes the app (Tauri) and extension icons from concept J. Run from the project root.
    src = concept_j().resize((1024, 1024), Image.LANCZOS)
    r = lambda s: src.resize((s, s), Image.LANCZOS)
    for name, s in (("32x32", 32), ("128x128", 128), ("128x128@2x", 256), ("icon", 512)):
        r(s).save(f"src-tauri/icons/{name}.png")
    r(256).save("src-tauri/icons/icon.ico", sizes=[(s, s) for s in (16, 20, 24, 32, 40, 48, 64, 128, 256)])
    for s in (16, 48, 128):
        r(s).save(f"extension/icons/{s}.png")
