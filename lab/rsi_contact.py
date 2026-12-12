"""Conservative contact certificates on immutable native request geometry."""
from math import isqrt
import re


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def distance_squared(p, a, b):
    """Squared distance to a closed segment, as an exact numerator and denominator."""
    x, y = p[0] - a[0], p[1] - a[1]
    dx, dy = b[0] - a[0], b[1] - a[1]
    length = dx * dx + dy * dy
    dot = x * dx + y * dy
    if dot <= 0:
        return x * x + y * y, 1
    if dot >= length:
        return (x - dx) ** 2 + (y - dy) ** 2, 1
    return (x * dy - y * dx) ** 2, length


def covered(box, outer, width, depth=10, *, max_cells=100_000):
    """Prove containment by covering the pad box with disks, independent of Rust.

    Double coordinates for integral cell centers. Each cell fits in its
    circumscribed disk. That disk must fit inside the polygon or in the
    stroke around one point of one segment. Inconclusive cells subdivide.
    """
    ring = [(2*x, 2*y) for x, y in outer]
    edges = list(zip(ring, ring[1:] + ring[:1]))
    pending = [(*box, depth)]
    visited = 0
    while pending:
        if visited >= max_cells:
            return False, visited
        x0, y0, x1, y1, level = pending.pop()
        visited += 1
        point = (x0 + x1, y0 + y1)
        r2 = (x1 - x0)**2 + (y1 - y0)**2
        radius = isqrt(r2)
        radius += radius**2 < r2
        inside, boundary_clear, in_stroke = False, True, False
        for a, b in edges:
            dx, dy = b[0] - a[0], b[1] - a[1]
            if (a[1] > point[1]) != (b[1] > point[1]):
                cross = dx * (point[1] - a[1]) - dy * (point[0] - a[0])
                if cross * dy > 0:
                    inside = not inside
            numerator, denominator = distance_squared(point, a, b)
            boundary_clear &= numerator >= r2 * denominator
            in_stroke |= radius <= width and numerator <= (width - radius)**2 * denominator
        if in_stroke or (inside and boundary_clear):
            continue
        if not level:
            return False, visited
        xm, ym = point[0] // 2, point[1] // 2
        for left, right in ((x0, xm), (xm, x1)):
            for top, bottom in ((y0, ym), (ym, y1)):
                pending.append((left, top, right, bottom, level - 1))
    return True, visited


def certificate(pad, graphic, *, max_cells=100_000):
    """Positive result rules out contact with the pad without crossing foreign copper."""
    shape, polygon = pad["shape"], graphic["shape"]
    require(polygon["kind"] == "polygon" and polygon["filled"] and not polygon.get("holes"),
            "requires a filled simple polygon")
    require(not pad.get("drill") and pad.get("layers", ["F.Cu"]) == [graphic["layer"]],
            "requires a surface pad on the same layer")
    require(pad["net"] and len(polygon["outer"]) >= 3, "missing pad net or polygon")
    if pad["net"] == graphic["net"]:
        return {"proved": False, "reason": "same net"}
    if shape["kind"] == "rect":
        x, y = pad["at"]
        hx, hy = shape["half_size_nm"]
        box = (x-hx, y-hy, x+hx, y+hy)
    else:
        require(shape["kind"] == "convex_polygon" and not shape.get("radius_nm"),
                "unsupported witness shape")
        xs, ys = zip(*shape["vertices"])
        box = (min(xs), min(ys), max(xs), max(ys))
    proved, count = covered(box, polygon["outer"], polygon["width_nm"], max_cells=max_cells)
    return dict(proved=proved, cells=count, bounds=box)


def refusal(row):
    return re.search(r"isolated surface pad (\S+) .*enclosed by foreign copper polygon (\S+)",
                     row.get("reason") or "")
