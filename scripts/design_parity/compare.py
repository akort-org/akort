from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

_YIQ_MAX_DELTA = 35215.0
_SSIM_C1 = (0.01 * 255.0) ** 2
_SSIM_C2 = (0.03 * 255.0) ** 2
_LUMA_R = 0.29889531
_LUMA_G = 0.58662247
_LUMA_B = 0.11448223
_STRIP_ROWS = 128

_CANVAS_BG = (20, 22, 26)
_HEADER_BG = (28, 31, 38)
_DIVIDER_COLOR = (46, 51, 62)
_TEXT_COLOR = (235, 238, 245)
_PASS_COLOR = (86, 211, 100)
_FAIL_COLOR = (255, 78, 92)
_MISMATCH_BANNER_BG = (185, 28, 44)
_AA_DIFF_COLOR = (235, 195, 56)
_NON_AA_DIFF_COLOR = (255, 38, 59)
_GUTTER = 16
_HEADER_HEIGHT = 34

__all__ = [
    "BoundingBox",
    "CompareOptions",
    "CompareResult",
    "compare_images",
    "compute_ssim",
    "compute_yiq_delta",
]


@dataclass(frozen=True)
class CompareOptions:
    max_diff_pct: float = 2.0
    color_threshold: float = 0.10
    min_ssim: float | None = 0.95
    ignore_aa: bool = True


@dataclass(frozen=True)
class BoundingBox:
    x: int
    y: int
    width: int
    height: int

    def to_dict(self) -> dict[str, int]:
        return {
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
        }

    def format_short(self) -> str:
        return f"{self.x},{self.y} {self.width}x{self.height}"


@dataclass(frozen=True)
class CompareResult:
    passed: bool
    reason: str
    ref_size: tuple[int, int]
    app_size: tuple[int, int]
    total_pixels: int
    diff_pixels: int
    aa_pixels: int
    diff_pct: float
    ssim: float | None
    diff_bbox: BoundingBox | None
    max_yiq_delta: float
    mean_yiq_delta: float
    diff_path: str | None = None
    side_by_side_path: str | None = None

    def to_dict(self) -> dict[str, object]:
        return {
            "passed": self.passed,
            "reason": self.reason,
            "ref_size": [self.ref_size[0], self.ref_size[1]],
            "app_size": [self.app_size[0], self.app_size[1]],
            "total_pixels": self.total_pixels,
            "diff_pixels": self.diff_pixels,
            "aa_pixels": self.aa_pixels,
            "diff_pct": self.diff_pct,
            "ssim": self.ssim,
            "diff_bbox": self.diff_bbox.to_dict() if self.diff_bbox is not None else None,
            "max_yiq_delta": self.max_yiq_delta,
            "mean_yiq_delta": self.mean_yiq_delta,
            "diff_path": self.diff_path,
            "side_by_side_path": self.side_by_side_path,
        }


def _validate_options(options: CompareOptions) -> None:
    if not (0.0 <= options.color_threshold <= 1.0):
        raise ValueError(f"color_threshold must be in [0.0, 1.0], got {options.color_threshold!r}")
    if not (0.0 <= options.max_diff_pct <= 100.0):
        raise ValueError(f"max_diff_pct must be in [0.0, 100.0], got {options.max_diff_pct!r}")
    if options.min_ssim is not None and not (0.0 <= options.min_ssim <= 1.0):
        raise ValueError(f"min_ssim must be None or in [0.0, 1.0], got {options.min_ssim!r}")


def _validate_rgba_pair(ref_rgba: np.ndarray, app_rgba: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    ref = np.asarray(ref_rgba, dtype=np.uint8)
    app = np.asarray(app_rgba, dtype=np.uint8)
    if ref.ndim != 3 or ref.shape[2] != 4:
        raise ValueError(f"ref_rgba must have shape (H, W, 4), got {ref.shape}")
    if app.ndim != 3 or app.shape[2] != 4:
        raise ValueError(f"app_rgba must have shape (H, W, 4), got {app.shape}")
    if ref.shape != app.shape:
        raise ValueError(f"RGBA shapes must match, got {ref.shape} vs {app.shape}")
    return ref, app


def _blend_to_white_num(rgba: np.ndarray) -> np.ndarray:
    # Exact int32 numerator ((255 - a) * 255 + c * a) avoids float drift on equal alpha composites.
    rgb = rgba[..., :3].astype(np.int32)
    alpha = rgba[..., 3]
    if alpha.size > 0 and int(alpha.min()) < 255:
        a = alpha.astype(np.int32)[..., None]
        return (255 - a) * 255 + rgb * a
    return rgb * 255


def _blend_to_white_rgb(rgba: np.ndarray) -> np.ndarray:
    if rgba.size > 0 and int(rgba[..., 3].min()) < 255:
        return _blend_to_white_num(rgba) / 255.0
    return rgba[..., :3].astype(np.float64)


def _compute_luma_into(rgba: np.ndarray, out: np.ndarray, tmp: np.ndarray) -> None:
    if rgba.size == 0:
        return
    if int(rgba[..., 3].min()) == 255:
        np.multiply(rgba[..., 0], _LUMA_R, out=out)
        np.multiply(rgba[..., 1], _LUMA_G, out=tmp)
        out += tmp
        np.multiply(rgba[..., 2], _LUMA_B, out=tmp)
        out += tmp
        return
    num = _blend_to_white_num(rgba)
    np.divide(num[..., 0], 255.0, out=out)
    out *= _LUMA_R
    np.divide(num[..., 1], 255.0, out=tmp)
    tmp *= _LUMA_G
    out += tmp
    np.divide(num[..., 2], 255.0, out=tmp)
    tmp *= _LUMA_B
    out += tmp


def _compute_luma(rgba: np.ndarray) -> np.ndarray:
    h, w = rgba.shape[:2]
    out = np.empty((h, w), dtype=np.float64)
    if h == 0 or w == 0:
        return out
    tmp = np.empty((h, w), dtype=np.float64)
    _compute_luma_into(rgba, out, tmp)
    return out


def _yiq_from_diffs(dr: np.ndarray, dg: np.ndarray, db: np.ndarray) -> np.ndarray:
    y = np.empty_like(dr, dtype=np.float64)
    tmp = np.empty_like(dr, dtype=np.float64)
    np.multiply(dr, _LUMA_R, out=y)
    np.multiply(dg, _LUMA_G, out=tmp)
    y += tmp
    np.multiply(db, _LUMA_B, out=tmp)
    y += tmp

    acc = np.empty_like(dr, dtype=np.float64)
    np.multiply(dr, 0.59597799, out=acc)
    np.multiply(dg, 0.27417610, out=tmp)
    acc -= tmp
    np.multiply(db, 0.32180189, out=tmp)
    acc -= tmp
    acc *= acc
    acc *= 0.299

    # Reuse dr, dg, db in place for Q to keep strip peak memory bounded.
    dr *= 0.21147017
    dg *= 0.52261711
    dr -= dg
    db *= 0.31114694
    dr += db
    dr *= dr
    dr *= 0.1957
    acc += dr

    np.multiply(y, y, out=tmp)
    tmp *= 0.5053
    acc += tmp

    np.negative(acc, out=acc, where=y > 0.0)
    return acc


def _yiq_delta_flat(ref_flat: np.ndarray, app_flat: np.ndarray) -> np.ndarray:
    if ref_flat.shape[0] == 0:
        return np.empty(0, dtype=np.float64)
    if int(ref_flat[:, 3].min()) == 255 and int(app_flat[:, 3].min()) == 255:
        dr = ref_flat[:, 0].astype(np.float64)
        dr -= app_flat[:, 0]
        dg = ref_flat[:, 1].astype(np.float64)
        dg -= app_flat[:, 1]
        db = ref_flat[:, 2].astype(np.float64)
        db -= app_flat[:, 2]
    else:
        diff_num = _blend_to_white_num(ref_flat)
        diff_num -= _blend_to_white_num(app_flat)
        dr = diff_num[:, 0] / 255.0
        dg = diff_num[:, 1] / 255.0
        db = diff_num[:, 2] / 255.0
    return _yiq_from_diffs(dr, dg, db)


def _yiq_delta_strip_dense(
    ref_strip: np.ndarray, app_strip: np.ndarray, changed: np.ndarray
) -> np.ndarray:
    if int(ref_strip[..., 3].min()) == 255 and int(app_strip[..., 3].min()) == 255:
        dr = ref_strip[..., 0].astype(np.float64)
        dr -= app_strip[..., 0]
        dg = ref_strip[..., 1].astype(np.float64)
        dg -= app_strip[..., 1]
        db = ref_strip[..., 2].astype(np.float64)
        db -= app_strip[..., 2]
    else:
        diff_num = _blend_to_white_num(ref_strip)
        diff_num -= _blend_to_white_num(app_strip)
        dr = diff_num[..., 0] / 255.0
        dg = diff_num[..., 1] / 255.0
        db = diff_num[..., 2] / 255.0
    signed = _yiq_from_diffs(dr, dg, db)
    signed[~changed] = 0.0
    return signed


def _pack_rgba(rgba: np.ndarray) -> np.ndarray:
    h, w = rgba.shape[:2]
    return np.ascontiguousarray(rgba, dtype=np.uint8).view(np.uint32).reshape(h, w)


def compute_yiq_delta(ref_rgba: np.ndarray, app_rgba: np.ndarray) -> np.ndarray:
    ref, app = _validate_rgba_pair(ref_rgba, app_rgba)
    h, w = ref.shape[:2]
    if h == 0 or w == 0:
        return np.empty((h, w), dtype=np.float64)

    out = np.zeros((h, w), dtype=np.float64)
    packed_ref = _pack_rgba(ref)
    packed_app = _pack_rgba(app)

    for y0 in range(0, h, _STRIP_ROWS):
        y1 = min(h, y0 + _STRIP_ROWS)
        changed = packed_ref[y0:y1] != packed_app[y0:y1]
        changed_count = int(np.count_nonzero(changed))
        if changed_count == 0:
            continue
        strip_ref = ref[y0:y1]
        strip_app = app[y0:y1]
        if changed_count * 4 < (y1 - y0) * w:
            out[y0:y1][changed] = _yiq_delta_flat(strip_ref[changed], strip_app[changed])
        else:
            out[y0:y1] = _yiq_delta_strip_dense(strip_ref, strip_app, changed)
    return out


def _box_mean_into(arr: np.ndarray, w: int, scratch: np.ndarray, out: np.ndarray) -> None:
    if w == 1:
        np.copyto(out, arr)
        return
    sc = scratch[: arr.shape[0] + 1, :]
    sc[0, :] = 0.0
    sc[:, 0] = 0.0
    np.cumsum(arr, axis=1, out=sc[1:, 1:])
    np.cumsum(sc[1:, 1:], axis=0, out=sc[1:, 1:])
    np.subtract(sc[w:, w:], sc[:-w, w:], out=out)
    out -= sc[w:, :-w]
    out += sc[:-w, :-w]
    out *= 1.0 / float(w * w)


def _compute_ssim_from_rgba(ref: np.ndarray, app: np.ndarray, window_size: int = 11) -> float:
    if window_size < 1:
        raise ValueError(f"window_size must be >= 1, got {window_size!r}")
    h, width = ref.shape[:2]
    if h == 0 or width == 0:
        raise ValueError("Cannot compute SSIM on empty images")
    if np.array_equal(ref, app):
        return 1.0

    w = min(window_size, h, width)
    if w % 2 == 0:
        w = max(1, w - 1)

    oh_total = h - w + 1
    ow = width - w + 1
    # Process luma and box means in L3-resident horizontal strips directly from RGBA.
    strip_out = min(64, oh_total)
    max_in = strip_out + w - 1

    scratch = np.empty((max_in + 1, width + 1), dtype=np.float64)
    luma1_buf = np.empty((max_in, width), dtype=np.float64)
    luma2_buf = np.empty((max_in, width), dtype=np.float64)
    prod = np.empty((max_in, width), dtype=np.float64)
    mu1 = np.empty((strip_out, ow), dtype=np.float64)
    mu2 = np.empty((strip_out, ow), dtype=np.float64)
    var1 = np.empty((strip_out, ow), dtype=np.float64)
    var2 = np.empty((strip_out, ow), dtype=np.float64)
    cov12 = np.empty((strip_out, ow), dtype=np.float64)
    mu1_mu2 = np.empty((strip_out, ow), dtype=np.float64)

    total_sum = 0.0
    for y0 in range(0, oh_total, strip_out):
        oh = min(strip_out, oh_total - y0)
        sh = oh + w - 1
        ref_slice = ref[y0 : y0 + sh]
        app_slice = app[y0 : y0 + sh]
        if np.array_equal(ref_slice, app_slice):
            total_sum += float(oh * ow)
            continue

        s1 = luma1_buf[:sh]
        s2 = luma2_buf[:sh]
        p = prod[:sh]
        _compute_luma_into(ref_slice, s1, p)
        _compute_luma_into(app_slice, s2, p)
        if np.array_equal(s1, s2):
            total_sum += float(oh * ow)
            continue

        m1 = mu1[:oh]
        m2 = mu2[:oh]
        v1 = var1[:oh]
        v2 = var2[:oh]
        c12 = cov12[:oh]
        m12 = mu1_mu2[:oh]

        _box_mean_into(s1, w, scratch, m1)
        _box_mean_into(s2, w, scratch, m2)

        np.multiply(s1, s1, out=p)
        _box_mean_into(p, w, scratch, v1)
        np.multiply(s2, s2, out=p)
        _box_mean_into(p, w, scratch, v2)
        np.multiply(s1, s2, out=p)
        _box_mean_into(p, w, scratch, c12)

        np.multiply(m1, m2, out=m12)
        c12 -= m12
        np.multiply(m1, m1, out=m1)
        np.multiply(m2, m2, out=m2)
        v1 -= m1
        np.maximum(v1, 0.0, out=v1)
        v2 -= m2
        np.maximum(v2, 0.0, out=v2)

        m12 *= 2.0
        m12 += _SSIM_C1
        c12 *= 2.0
        c12 += _SSIM_C2
        m12 *= c12

        m1 += m2
        m1 += _SSIM_C1
        v1 += v2
        v1 += _SSIM_C2
        m1 *= v1

        m12 /= m1
        total_sum += float(m12.sum())

    return float(np.clip(total_sum / float(oh_total * ow), -1.0, 1.0))


def compute_ssim(ref_rgba: np.ndarray, app_rgba: np.ndarray, window_size: int = 11) -> float:
    ref, app = _validate_rgba_pair(ref_rgba, app_rgba)
    return _compute_ssim_from_rgba(ref, app, window_size=window_size)


def _has_many_siblings_strip(
    packed_halo: np.ndarray, m0: int, m1: int, halo_y0: int, total_h: int
) -> np.ndarray:
    # Matches Mapbox pixelmatch v5.3.0 hasManySiblings with global border +1 offset.
    sh, w = packed_halo.shape
    mh = m1 - m0
    counts = np.zeros((mh, w), dtype=np.uint8)
    counts[:, 0] = 1
    counts[:, -1] = 1
    if halo_y0 + m0 == 0:
        counts[0, :] = 1
    if halo_y0 + m1 == total_h:
        counts[-1, :] = 1

    for dy in (-1, 0, 1):
        ctr_y0 = max(m0, -dy)
        ctr_y1 = min(m1, sh - dy)
        if ctr_y0 >= ctr_y1:
            continue
        dst_y0 = ctr_y0 - m0
        dst_y1 = ctr_y1 - m0
        nb_y0 = ctr_y0 + dy
        nb_y1 = ctr_y1 + dy
        for dx in (-1, 0, 1):
            if dy == 0 and dx == 0:
                continue
            dst_x0 = max(0, -dx)
            dst_x1 = min(w, w - dx)
            if dst_x0 >= dst_x1:
                continue
            nb_x0 = dst_x0 + dx
            nb_x1 = dst_x1 + dx
            counts[dst_y0:dst_y1, dst_x0:dst_x1] += (
                packed_halo[ctr_y0:ctr_y1, dst_x0:dst_x1]
                == packed_halo[nb_y0:nb_y1, nb_x0:nb_x1]
            )
    return counts > 2


def _aa_strip_sparse(
    luma_halo: np.ndarray,
    many_both: np.ndarray,
    cy_core: np.ndarray,
    cx: np.ndarray,
    c0: int,
    m0: int,
    core_y0: int,
    total_h: int,
) -> np.ndarray:
    n = cy_core.size
    if n == 0:
        return np.zeros(0, dtype=bool)

    sh, w = luma_halo.shape
    cy = cy_core + c0
    gy = cy_core + core_y0
    center_luma = luma_halo[cy, cx]

    zeroes = ((cx == 0) | (cx == w - 1) | (gy == 0) | (gy == total_h - 1)).astype(np.uint8)
    min_delta = np.zeros(n, dtype=np.float64)
    max_delta = np.zeros(n, dtype=np.float64)
    min_has_many = np.zeros(n, dtype=bool)
    max_has_many = np.zeros(n, dtype=bool)

    for dx in (-1, 0, 1):
        nx = cx + dx
        x_valid = (nx >= 0) & (nx < w)
        sx = np.where(x_valid, nx, cx)
        for dy in (-1, 0, 1):
            if dx == 0 and dy == 0:
                continue
            ny = cy + dy
            in_bounds = x_valid & (ny >= 0) & (ny < sh)
            sy = np.where(in_bounds, ny, cy)
            delta = center_luma - luma_halo[sy, sx]

            zeroes += in_bounds & (delta == 0.0)

            better_min = in_bounds & (delta < min_delta)
            if np.any(better_min):
                min_delta = np.where(better_min, delta, min_delta)
                min_has_many = np.where(better_min, many_both[sy - m0, sx], min_has_many)

            better_max = in_bounds & (delta > max_delta)
            if np.any(better_max):
                max_delta = np.where(better_max, delta, max_delta)
                max_has_many = np.where(better_max, many_both[sy - m0, sx], max_has_many)

    return (zeroes <= 2) & (min_delta < 0.0) & (max_delta > 0.0) & (min_has_many | max_has_many)


def _aa_strip_dense(
    luma_halo: np.ndarray,
    many_both: np.ndarray,
    c0: int,
    c1: int,
    m0: int,
    core_y0: int,
    core_y1: int,
    total_h: int,
) -> np.ndarray:
    sh, w = luma_halo.shape
    ch = c1 - c0
    center = luma_halo[c0:c1]

    zeroes = np.zeros((ch, w), dtype=np.uint8)
    zeroes[:, 0] = 1
    zeroes[:, -1] = 1
    if core_y0 == 0:
        zeroes[0, :] = 1
    if core_y1 == total_h:
        zeroes[-1, :] = 1

    min_delta = np.zeros((ch, w), dtype=np.float64)
    max_delta = np.zeros((ch, w), dtype=np.float64)
    min_has_many = np.zeros((ch, w), dtype=bool)
    max_has_many = np.zeros((ch, w), dtype=bool)
    delta_buf = np.empty((ch, w), dtype=np.float64)
    mask_buf = np.empty((ch, w), dtype=bool)

    for dx in (-1, 0, 1):
        dst_x0 = max(0, -dx)
        dst_x1 = min(w, w - dx)
        if dst_x0 >= dst_x1:
            continue
        nb_x0 = dst_x0 + dx
        nb_x1 = dst_x1 + dx
        for dy in (-1, 0, 1):
            if dx == 0 and dy == 0:
                continue
            ctr_y0 = max(c0, -dy)
            ctr_y1 = min(c1, sh - dy)
            if ctr_y0 >= ctr_y1:
                continue
            dst_y0 = ctr_y0 - c0
            dst_y1 = ctr_y1 - c0
            nb_y0 = ctr_y0 + dy
            nb_y1 = ctr_y1 + dy
            mb_y0 = nb_y0 - m0
            mb_y1 = nb_y1 - m0

            d = delta_buf[dst_y0:dst_y1, dst_x0:dst_x1]
            np.subtract(
                center[dst_y0:dst_y1, dst_x0:dst_x1],
                luma_halo[nb_y0:nb_y1, nb_x0:nb_x1],
                out=d,
            )

            m = mask_buf[dst_y0:dst_y1, dst_x0:dst_x1]
            np.equal(d, 0.0, out=m)
            zeroes[dst_y0:dst_y1, dst_x0:dst_x1] += m

            md = min_delta[dst_y0:dst_y1, dst_x0:dst_x1]
            np.less(d, md, out=m)
            np.copyto(md, d, where=m)
            np.copyto(
                min_has_many[dst_y0:dst_y1, dst_x0:dst_x1],
                many_both[mb_y0:mb_y1, nb_x0:nb_x1],
                where=m,
            )

            xd = max_delta[dst_y0:dst_y1, dst_x0:dst_x1]
            np.greater(d, xd, out=m)
            np.copyto(xd, d, where=m)
            np.copyto(
                max_has_many[dst_y0:dst_y1, dst_x0:dst_x1],
                many_both[mb_y0:mb_y1, nb_x0:nb_x1],
                where=m,
            )

    return (zeroes <= 2) & (min_delta < 0.0) & (max_delta > 0.0) & (min_has_many | max_has_many)


def _detect_aa_strip(
    ref_luma_halo: np.ndarray,
    app_luma_halo: np.ndarray,
    many_both: np.ndarray,
    raw_diff_mask: np.ndarray,
    c0: int,
    c1: int,
    m0: int,
    core_y0: int,
    core_y1: int,
    total_h: int,
) -> np.ndarray:
    core_h, w = raw_diff_mask.shape
    raw_count = int(np.count_nonzero(raw_diff_mask))
    if raw_count == 0:
        return np.zeros((core_h, w), dtype=bool)

    if raw_count * 16 < core_h * w:
        aa_mask = np.zeros((core_h, w), dtype=bool)
        cy, cx = np.nonzero(raw_diff_mask)
        is_aa1 = _aa_strip_sparse(ref_luma_halo, many_both, cy, cx, c0, m0, core_y0, total_h)
        if np.any(is_aa1):
            aa_mask[cy[is_aa1], cx[is_aa1]] = True
        rem = ~is_aa1
        if np.any(rem):
            ry = cy[rem]
            rx = cx[rem]
            is_aa2 = _aa_strip_sparse(app_luma_halo, many_both, ry, rx, c0, m0, core_y0, total_h)
            if np.any(is_aa2):
                aa_mask[ry[is_aa2], rx[is_aa2]] = True
        return aa_mask

    aa1 = _aa_strip_dense(ref_luma_halo, many_both, c0, c1, m0, core_y0, core_y1, total_h)
    aa1 &= raw_diff_mask
    if np.array_equal(aa1, raw_diff_mask):
        return aa1
    aa2 = _aa_strip_dense(app_luma_halo, many_both, c0, c1, m0, core_y0, core_y1, total_h)
    aa2 &= raw_diff_mask
    aa1 |= aa2
    return aa1


def _load_default_font(size: int = 15) -> ImageFont.ImageFont | ImageFont.FreeTypeFont:
    try:
        return ImageFont.load_default(size=size)
    except TypeError:
        return ImageFont.load_default()


def _rgba_to_display_rgb(rgba: np.ndarray) -> Image.Image:
    h, w = rgba.shape[:2]
    if rgba.size == 0 or int(rgba[..., 3].min()) == 255:
        return Image.fromarray(rgba[..., :3], mode="RGB")
    out = np.empty((h, w, 3), dtype=np.uint8)
    for y0 in range(0, h, _STRIP_ROWS):
        y1 = min(h, y0 + _STRIP_ROWS)
        num = _blend_to_white_num(rgba[y0:y1])
        out[y0:y1] = ((num + 127) // 255).astype(np.uint8)
    return Image.fromarray(out, mode="RGB")


def _paint_diff_strip(
    diff_rgb: np.ndarray,
    y0: int,
    y1: int,
    ref_luma_core: np.ndarray,
    non_aa_mask: np.ndarray | None,
    aa_mask: np.ndarray | None,
) -> None:
    gray = (ref_luma_core * 0.35 + 24.0).astype(np.uint8)
    strip_rgb = diff_rgb[y0:y1]
    strip_rgb[..., 0] = gray
    strip_rgb[..., 1] = gray
    strip_rgb[..., 2] = gray
    if aa_mask is not None and np.any(aa_mask):
        strip_rgb[aa_mask] = _AA_DIFF_COLOR
    if non_aa_mask is not None and np.any(non_aa_mask):
        strip_rgb[non_aa_mask] = _NON_AA_DIFF_COLOR


def _render_side_by_side(
    ref_rgba: np.ndarray,
    app_rgba: np.ndarray,
    diff_img: Image.Image,
    diff_pct: float,
    ssim: float,
    passed: bool,
) -> Image.Image:
    h, w = ref_rgba.shape[:2]
    canvas_w = 3 * w + 4 * _GUTTER
    canvas_h = _HEADER_HEIGHT + h + _GUTTER
    canvas = Image.new("RGB", (canvas_w, canvas_h), _CANVAS_BG)
    draw = ImageDraw.Draw(canvas)

    draw.rectangle([(0, 0), (canvas_w - 1, _HEADER_HEIGHT - 1)], fill=_HEADER_BG)
    draw.line([(0, _HEADER_HEIGHT - 1), (canvas_w - 1, _HEADER_HEIGHT - 1)], fill=_DIVIDER_COLOR)

    font = _load_default_font(size=15)
    x_ref = _GUTTER
    x_app = _GUTTER + w + _GUTTER
    x_diff = _GUTTER + 2 * (w + _GUTTER)

    status_text = "PASS" if passed else "FAIL"
    diff_label = f"DIFF ({diff_pct:.2f}% | SSIM {ssim:.3f} | {status_text})"
    draw.text((x_ref, 8), f"REF ({w}x{h})", fill=_TEXT_COLOR, font=font)
    draw.text((x_app, 8), f"APP ({w}x{h})", fill=_TEXT_COLOR, font=font)
    draw.text((x_diff, 8), diff_label, fill=_PASS_COLOR if passed else _FAIL_COLOR, font=font)

    canvas.paste(_rgba_to_display_rgb(ref_rgba), (x_ref, _HEADER_HEIGHT))
    canvas.paste(_rgba_to_display_rgb(app_rgba), (x_app, _HEADER_HEIGHT))
    canvas.paste(diff_img, (x_diff, _HEADER_HEIGHT))
    return canvas


def _render_dimension_mismatch(ref_rgba: np.ndarray, app_rgba: np.ndarray) -> Image.Image:
    ref_h, ref_w = ref_rgba.shape[:2]
    app_h, app_w = app_rgba.shape[:2]
    banner_h = 36
    sub_h = 28
    top_h = banner_h + sub_h
    panel_h = max(ref_h, app_h)
    canvas_w = max(ref_w + app_w + 3 * _GUTTER, 540)
    canvas_h = top_h + panel_h + _GUTTER

    canvas = Image.new("RGB", (canvas_w, canvas_h), _CANVAS_BG)
    draw = ImageDraw.Draw(canvas)
    font = _load_default_font(size=15)

    draw.rectangle([(0, 0), (canvas_w - 1, banner_h - 1)], fill=_MISMATCH_BANNER_BG)
    header_text = f"SIZE MISMATCH: REF {ref_w}x{ref_h} vs APP {app_w}x{app_h}"
    draw.text((_GUTTER, 9), header_text, fill=(255, 255, 255), font=font)

    draw.rectangle([(0, banner_h), (canvas_w - 1, top_h - 1)], fill=_HEADER_BG)
    draw.line([(0, top_h - 1), (canvas_w - 1, top_h - 1)], fill=_DIVIDER_COLOR)

    x_ref = _GUTTER
    x_app = _GUTTER + ref_w + _GUTTER
    draw.text((x_ref, banner_h + 6), f"REF ({ref_w}x{ref_h})", fill=_TEXT_COLOR, font=font)
    draw.text((x_app, banner_h + 6), f"APP ({app_w}x{app_h})", fill=_TEXT_COLOR, font=font)

    canvas.paste(_rgba_to_display_rgb(ref_rgba), (x_ref, top_h))
    canvas.paste(_rgba_to_display_rgb(app_rgba), (x_app, top_h))
    return canvas


def _save_png(image: Image.Image, path: Path) -> str:
    path.parent.mkdir(parents=True, exist_ok=True)
    # compress_level=1 stays lossless while keeping large 3-panel PNG saves fast.
    image.save(path, format="PNG", compress_level=1)
    return str(path)


def _load_rgba(path: Path) -> np.ndarray:
    with Image.open(path) as img:
        rgba_img = img if img.mode == "RGBA" else img.convert("RGBA")
        return np.asarray(rgba_img, dtype=np.uint8)


def _validate_output_paths(
    ref_path: Path,
    app_path: Path,
    diff_path: Path | None,
    side_by_side_path: Path | None,
) -> None:
    ref_resolved = ref_path.resolve()
    app_resolved = app_path.resolve()
    diff_resolved: Path | None = None
    sbs_resolved: Path | None = None

    if diff_path is not None:
        diff_resolved = diff_path.resolve()
        if diff_resolved == ref_resolved:
            raise ValueError(f"diff_path must not alias ref_path: {diff_path}")
        if diff_resolved == app_resolved:
            raise ValueError(f"diff_path must not alias app_path: {diff_path}")

    if side_by_side_path is not None:
        sbs_resolved = side_by_side_path.resolve()
        if sbs_resolved == ref_resolved:
            raise ValueError(f"side_by_side_path must not alias ref_path: {side_by_side_path}")
        if sbs_resolved == app_resolved:
            raise ValueError(f"side_by_side_path must not alias app_path: {side_by_side_path}")

    if diff_resolved is not None and sbs_resolved is not None and diff_resolved == sbs_resolved:
        raise ValueError(
            f"diff_path and side_by_side_path must not alias the same path: {diff_path}"
        )


def compare_images(
    ref_path: Path,
    app_path: Path,
    options: CompareOptions | None = None,
    *,
    diff_path: Path | None = None,
    side_by_side_path: Path | None = None,
) -> CompareResult:
    opts = options if options is not None else CompareOptions()
    _validate_options(opts)
    _validate_output_paths(
        Path(ref_path),
        Path(app_path),
        Path(diff_path) if diff_path is not None else None,
        Path(side_by_side_path) if side_by_side_path is not None else None,
    )

    ref_rgba = _load_rgba(Path(ref_path))
    app_rgba = _load_rgba(Path(app_path))
    ref_h, ref_w = ref_rgba.shape[:2]
    app_h, app_w = app_rgba.shape[:2]
    ref_size = (int(ref_w), int(ref_h))
    app_size = (int(app_w), int(app_h))
    total_pixels = int(ref_w * ref_h)

    if ref_size != app_size:
        if diff_path is not None:
            Path(diff_path).unlink(missing_ok=True)
        saved_sbs: str | None = None
        if side_by_side_path is not None:
            mismatch_img = _render_dimension_mismatch(ref_rgba, app_rgba)
            saved_sbs = _save_png(mismatch_img, Path(side_by_side_path))
        return CompareResult(
            passed=False,
            reason="dimension_mismatch",
            ref_size=ref_size,
            app_size=app_size,
            total_pixels=total_pixels,
            diff_pixels=total_pixels,
            aa_pixels=0,
            diff_pct=100.0,
            ssim=None,
            diff_bbox=None,
            max_yiq_delta=0.0,
            mean_yiq_delta=0.0,
            diff_path=None,
            side_by_side_path=saved_sbs,
        )

    identical = np.array_equal(ref_rgba, app_rgba)
    need_render = diff_path is not None or side_by_side_path is not None
    diff_rgb: np.ndarray | None = None

    if identical:
        diff_pixels = 0
        aa_pixels = 0
        diff_pct = 0.0
        ssim = 1.0
        diff_bbox = None
        max_yiq_delta = 0.0
        mean_yiq_delta = 0.0
        if need_render:
            diff_rgb = np.empty((ref_h, ref_w, 3), dtype=np.uint8)
            luma_buf = np.empty((min(_STRIP_ROWS, ref_h), ref_w), dtype=np.float64)
            tmp_buf = np.empty((min(_STRIP_ROWS, ref_h), ref_w), dtype=np.float64)
            for y0 in range(0, ref_h, _STRIP_ROWS):
                y1 = min(ref_h, y0 + _STRIP_ROWS)
                sh = y1 - y0
                _compute_luma_into(ref_rgba[y0:y1], luma_buf[:sh], tmp_buf[:sh])
                _paint_diff_strip(diff_rgb, y0, y1, luma_buf[:sh], None, None)
    else:
        ssim = _compute_ssim_from_rgba(ref_rgba, app_rgba)
        if need_render:
            diff_rgb = np.empty((ref_h, ref_w, 3), dtype=np.uint8)
        max_delta = _YIQ_MAX_DELTA * (opts.color_threshold * opts.color_threshold)
        packed_ref = _pack_rgba(ref_rgba)
        packed_app = _pack_rgba(app_rgba)

        diff_pixels = 0
        aa_pixels = 0
        max_yiq_delta = 0.0
        sum_yiq_delta = 0.0
        bbox_x_min = ref_w
        bbox_x_max = -1
        bbox_y_min = ref_h
        bbox_y_max = -1

        max_halo_h = min(ref_h, _STRIP_ROWS + 4)
        ref_luma_buf = np.empty((max_halo_h, ref_w), dtype=np.float64)
        app_luma_buf = np.empty((max_halo_h, ref_w), dtype=np.float64)
        luma_tmp_buf = np.empty((max_halo_h, ref_w), dtype=np.float64)

        for core_y0 in range(0, ref_h, _STRIP_ROWS):
            core_y1 = min(ref_h, core_y0 + _STRIP_ROWS)
            core_h = core_y1 - core_y0
            changed = packed_ref[core_y0:core_y1] != packed_app[core_y0:core_y1]
            changed_count = int(np.count_nonzero(changed))

            if changed_count == 0:
                if diff_rgb is not None:
                    _compute_luma_into(
                        ref_rgba[core_y0:core_y1],
                        ref_luma_buf[:core_h],
                        luma_tmp_buf[:core_h],
                    )
                    _paint_diff_strip(diff_rgb, core_y0, core_y1, ref_luma_buf[:core_h], None, None)
                continue

            strip_ref = ref_rgba[core_y0:core_y1]
            strip_app = app_rgba[core_y0:core_y1]
            if changed_count * 4 < core_h * ref_w:
                abs_c = np.abs(_yiq_delta_flat(strip_ref[changed], strip_app[changed]))
                strip_max = float(abs_c.max())
                if strip_max > max_yiq_delta:
                    max_yiq_delta = strip_max
                sum_yiq_delta += float(abs_c.sum())
                raw_diff_mask = np.zeros((core_h, ref_w), dtype=bool)
                raw_diff_mask[changed] = abs_c > max_delta
                del abs_c
            else:
                abs_delta = _yiq_delta_strip_dense(strip_ref, strip_app, changed)
                np.abs(abs_delta, out=abs_delta)
                strip_max = float(abs_delta.max())
                if strip_max > max_yiq_delta:
                    max_yiq_delta = strip_max
                sum_yiq_delta += float(abs_delta.sum())
                raw_diff_mask = abs_delta > max_delta
                del abs_delta

            ref_luma_core: np.ndarray | None = None
            aa_mask: np.ndarray | None = None
            non_aa_mask = raw_diff_mask

            if opts.ignore_aa and np.any(raw_diff_mask):
                # 2-row halo lets AA inspect [y-1, y+1] and hasManySiblings inspect [y-2, y+2].
                halo_y0 = max(0, core_y0 - 2)
                halo_y1 = min(ref_h, core_y1 + 2)
                halo_h = halo_y1 - halo_y0
                c0 = core_y0 - halo_y0
                c1 = core_y1 - halo_y0
                m0 = max(0, core_y0 - 1) - halo_y0
                m1 = min(ref_h, core_y1 + 1) - halo_y0

                many_both = _has_many_siblings_strip(
                    packed_ref[halo_y0:halo_y1], m0, m1, halo_y0, ref_h
                ) & _has_many_siblings_strip(
                    packed_app[halo_y0:halo_y1], m0, m1, halo_y0, ref_h
                )
                if np.any(many_both):
                    ref_luma_halo = ref_luma_buf[:halo_h]
                    app_luma_halo = app_luma_buf[:halo_h]
                    _compute_luma_into(ref_rgba[halo_y0:halo_y1], ref_luma_halo, luma_tmp_buf[:halo_h])
                    _compute_luma_into(app_rgba[halo_y0:halo_y1], app_luma_halo, luma_tmp_buf[:halo_h])
                    ref_luma_core = ref_luma_halo[c0:c1]
                    aa_mask = _detect_aa_strip(
                        ref_luma_halo,
                        app_luma_halo,
                        many_both,
                        raw_diff_mask,
                        c0,
                        c1,
                        m0,
                        core_y0,
                        core_y1,
                        ref_h,
                    )
                    strip_aa = int(np.count_nonzero(aa_mask))
                    if strip_aa > 0:
                        aa_pixels += strip_aa
                        non_aa_mask = raw_diff_mask & (~aa_mask)

            strip_diff = int(np.count_nonzero(non_aa_mask))
            if strip_diff > 0:
                diff_pixels += strip_diff
                ys = np.flatnonzero(np.any(non_aa_mask, axis=1))
                xs = np.flatnonzero(np.any(non_aa_mask, axis=0))
                y_min_s = core_y0 + int(ys[0])
                y_max_s = core_y0 + int(ys[-1])
                x_min_s = int(xs[0])
                x_max_s = int(xs[-1])
                if y_min_s < bbox_y_min:
                    bbox_y_min = y_min_s
                if y_max_s > bbox_y_max:
                    bbox_y_max = y_max_s
                if x_min_s < bbox_x_min:
                    bbox_x_min = x_min_s
                if x_max_s > bbox_x_max:
                    bbox_x_max = x_max_s

            if diff_rgb is not None:
                if ref_luma_core is None:
                    ref_luma_core = ref_luma_buf[:core_h]
                    _compute_luma_into(strip_ref, ref_luma_core, luma_tmp_buf[:core_h])
                _paint_diff_strip(diff_rgb, core_y0, core_y1, ref_luma_core, non_aa_mask, aa_mask)

        mean_yiq_delta = (sum_yiq_delta / float(total_pixels)) if total_pixels > 0 else 0.0
        diff_pct = (100.0 * diff_pixels / total_pixels) if total_pixels > 0 else 0.0
        diff_bbox = (
            BoundingBox(
                x=bbox_x_min,
                y=bbox_y_min,
                width=bbox_x_max - bbox_x_min + 1,
                height=bbox_y_max - bbox_y_min + 1,
            )
            if diff_pixels > 0
            else None
        )

    diff_ok = diff_pct <= opts.max_diff_pct
    ssim_ok = (opts.min_ssim is None) or (ssim >= opts.min_ssim)
    if diff_ok and ssim_ok:
        passed = True
        reason = "ok"
    elif not diff_ok and not ssim_ok:
        passed = False
        reason = "diff_pct_and_ssim_failed"
    elif not diff_ok:
        passed = False
        reason = "diff_pct_exceeded"
    else:
        passed = False
        reason = "ssim_below_min"

    saved_diff: str | None = None
    saved_sbs = None
    if diff_rgb is not None:
        diff_img = Image.fromarray(diff_rgb, mode="RGB")
        if diff_path is not None:
            saved_diff = _save_png(diff_img, Path(diff_path))
        if side_by_side_path is not None:
            sbs_img = _render_side_by_side(ref_rgba, app_rgba, diff_img, diff_pct, ssim, passed)
            saved_sbs = _save_png(sbs_img, Path(side_by_side_path))

    return CompareResult(
        passed=passed,
        reason=reason,
        ref_size=ref_size,
        app_size=app_size,
        total_pixels=total_pixels,
        diff_pixels=diff_pixels,
        aa_pixels=aa_pixels,
        diff_pct=diff_pct,
        ssim=ssim,
        diff_bbox=diff_bbox,
        max_yiq_delta=max_yiq_delta,
        mean_yiq_delta=mean_yiq_delta,
        diff_path=saved_diff,
        side_by_side_path=saved_sbs,
    )
