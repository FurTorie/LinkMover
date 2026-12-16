"""Génère le logo de LinkMover : python assets/make_icon.py [variante] (Pillow requis).

Produit, à côté de ce script :
  - linkmover.ico  : icône de l'exe et de l'installeur (16 à 256 px) ;
  - icon-128.rgba  : la même en 128 x 128, pixels RGBA bruts, pour l'icône de la fenêtre ;
  - linkmover.png  : aperçu 512 px.
"""

import sys
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

HERE = Path(__file__).resolve().parent
S = 1024  # dessin en grand, réduit ensuite
WHITE = (255, 255, 255, 255)
GREEN = (70, 220, 120, 255)
HOLE = (20, 60, 160, 255)


def black():
    return Image.new("L", (S, S), 0)


def gradient(top, bottom):
    g = Image.new("RGBA", (S, S))
    d = ImageDraw.Draw(g)
    for y in range(S):
        t = y / (S - 1)
        d.line([(0, y), (S, y)], fill=tuple(round(a + (b - a) * t) for a, b in zip(top, bottom)) + (255,))
    return g


def ring(cx, cy, length, thick, width):
    """Maillon : rectangle très arrondi évidé, horizontal, centré en (cx, cy)."""
    m = black()
    d = ImageDraw.Draw(m)
    box = [cx - length / 2, cy - thick / 2, cx + length / 2, cy + thick / 2]
    d.rounded_rectangle(box, radius=thick / 2, fill=255)
    d.rounded_rectangle([box[0] + width, box[1] + width, box[2] - width, box[3] - width], radius=thick / 2 - width, fill=0)
    return m


def chain(cx, cy, k=1.0, angle=-45):
    """Deux maillons entrelacés : le bout de chacun passe dans le trou de l'autre ; celui de droite
    est dessus en haut, dessous en bas. Là où ils se croisent, celui du dessous est coupé par un liseré."""
    length, thick, width, gap = 500 * k, 240 * k, 70 * k, 160 * k
    a = ring(S / 2 - gap, S / 2, length, thick, width)
    b = ring(S / 2 + gap, S / 2, length, thick, width)
    top = black()
    ImageDraw.Draw(top).rectangle([0, 0, S, S / 2], fill=255)
    grow = lambda m: m.filter(ImageFilter.MaxFilter(int(27 * k) | 1))
    a2 = ImageChops.subtract(a, ImageChops.multiply(grow(b), top))
    b2 = ImageChops.subtract(b, ImageChops.multiply(grow(a), ImageChops.invert(top)))
    m = ImageChops.lighter(a2, b2).rotate(angle, resample=Image.BICUBIC, center=(S / 2, S / 2))
    return ImageChops.offset(m, int(cx - S / 2), int(cy - S / 2))


def background(img):
    mask = black()
    ImageDraw.Draw(mask).rounded_rectangle([40, 40, S - 40, S - 40], radius=220, fill=255)
    img.paste(gradient((64, 156, 255), (20, 72, 196)), (0, 0), mask)
    return mask


def paint(img, mask, shape, color):
    """Forme pleine avec une ombre douce dessous."""
    sh = shape.filter(ImageFilter.GaussianBlur(18)).point(lambda v: v * 0.35)
    img.paste((8, 30, 90, 255), (0, 18), ImageChops.multiply(sh, mask))
    img.paste(color, (0, 0), shape)


def cut(shape, by, px):
    """Retire de `shape` la forme `by` élargie de `px` : un liseré entre deux objets superposés."""
    return ImageChops.subtract(shape, by.filter(ImageFilter.MaxFilter(px | 1)))


def drive(img, mask, x0, y0, x1, y1, used=0.3):
    """Disque dur vu de face : boîtier blanc, jauge de place presque vide, voyant vert."""
    h = y1 - y0
    body = black()
    ImageDraw.Draw(body).rounded_rectangle([x0, y0, x1, y1], radius=h * 0.28, fill=255)
    track = [x0 + h * 0.3, y0 + h * 0.37, x1 - h * 0.66, y1 - h * 0.37]
    led = [x1 - h * 0.5, y0 + h * 0.34, x1 - h * 0.18, y1 - h * 0.34]
    r = (track[3] - track[1]) / 2
    paint(img, mask, body, WHITE)
    holes = black()
    d = ImageDraw.Draw(holes)
    d.rounded_rectangle(track, radius=r, fill=255)
    d.ellipse(led, fill=255)
    img.paste(HOLE, (0, 0), holes)
    fill = black()
    d = ImageDraw.Draw(fill)
    d.rounded_rectangle([track[0], track[1], track[0] + max(2 * r, (track[2] - track[0]) * used), track[3]], radius=r, fill=255)
    d.ellipse([led[0] + h * 0.05, led[1] + h * 0.05, led[2] - h * 0.05, led[3] - h * 0.05], fill=255)
    img.paste(GREEN, (0, 0), fill)
    return body


def variant_disque():
    """Disque presque vide en bas, chaîne au-dessus : « libère ton disque »."""
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    mask = background(img)
    drive(img, mask, 140, 610, 884, 860)
    paint(img, mask, chain(S / 2, 330, k=0.74), WHITE)
    return img


def variant_dossier():
    """Dossier jaune relié par la chaîne à un disque presque vide : « le dossier part sur un autre disque »."""
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    mask = background(img)
    drive(img, mask, 140, 660, 884, 880)
    folder = black()
    d = ImageDraw.Draw(folder)
    d.rounded_rectangle([150, 170, 380, 280], radius=40, fill=255)  # onglet
    d.rounded_rectangle([150, 220, 590, 570], radius=50, fill=255)
    paint(img, mask, folder, (240, 180, 40, 255))
    front = black()
    ImageDraw.Draw(front).rounded_rectangle([150, 290, 590, 570], radius=50, fill=255)
    img.paste((255, 208, 80, 255), (0, 0), front)
    paint(img, mask, cut(chain(720, 400, k=0.5), folder, 25), WHITE)
    return img


VARIANTS = {"disque": variant_disque, "dossier": variant_dossier}


def save(img):
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    img.save(HERE / "linkmover.ico", sizes=[(s, s) for s in sizes])
    img.resize((512, 512), Image.LANCZOS).save(HERE / "linkmover.png")
    (HERE / "icon-128.rgba").write_bytes(img.resize((128, 128), Image.LANCZOS).tobytes())


def main():
    name = sys.argv[1] if len(sys.argv) > 1 else "dossier"
    save(VARIANTS[name]())
    print("logo", name, "écrit dans", HERE)


if __name__ == "__main__":
    main()
