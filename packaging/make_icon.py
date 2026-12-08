# -*- coding: utf-8 -*-
"""生成 agentHUB 的应用图标（纯标准库，不依赖 Pillow）。

设计与页面里的 agenthub/web/logo.svg 一致：蓝色渐变圆角方块 + 白色「中枢与三个节点」，
寓意多个工具的会话在这里汇合、再交接出去。高对比、形状简单，Dock / 任务栏的小尺寸下也认得出。

渲染用有向距离场逐像素算覆盖率（自带抗锯齿），16px 到 1024px 都清晰。
  python packaging/make_icon.py [输出.ico]     → Windows 多尺寸 ICO
  make_icns.py 复用 render_rgba() 生成 macOS 的 .icns
"""

import math
import os
import struct
import sys
import zlib

TOP = (79, 123, 255)      # 渐变起点（左上）#4f7bff
BOTTOM = (35, 70, 216)    # 渐变终点（右下）#2346d8
WHITE = (255, 255, 255)
CORE = (47, 91, 240)      # 中心点 #2f5bf0

# 图形坐标取自 logo.svg 的 64 网格，归一到 0..1
CENTER = (0.5, 0.5)
NODES = [(17 / 64, 19 / 64), (47 / 64, 19 / 64), (32 / 64, 48 / 64)]
LINK_W = 3.6 / 64
CENTER_R = 8 / 64
NODE_R = 5.2 / 64
CORE_R = 3.4 / 64
CORNER = 15 / 64


def _cov(d: float) -> float:
    """有向距离（像素，负数在形状内）→ 覆盖率，边缘 1px 过渡。"""
    return 0.0 if d >= 0.5 else 1.0 if d <= -0.5 else 0.5 - d


def _seg_dist(px, py, ax, ay, bx, by):
    vx, vy, wx, wy = bx - ax, by - ay, px - ax, py - ay
    t = max(0.0, min(1.0, (wx * vx + wy * vy) / (vx * vx + vy * vy)))
    return math.hypot(wx - vx * t, wy - vy * t)


def render_rgba(size: int, pad: float = 0.0) -> bytes:
    """返回自上而下的 RGBA 像素。pad：方块四周留白占边长的比例（macOS 规范约 10%）。"""
    body = size * (1 - 2 * pad)
    off = size * pad
    half = body / 2
    radius = body * CORNER
    sc = lambda p: (off + p[0] * body, off + p[1] * body)
    cx, cy = sc(CENTER)
    nodes = [sc(n) for n in NODES]
    link_w = max(1.0, body * LINK_W)
    node_r = max(1.1, body * NODE_R)
    center_r = max(1.6, body * CENTER_R)
    core_r = body * CORE_R
    out = bytearray()
    for y in range(size):
        py = y + 0.5
        for x in range(size):
            px = x + 0.5
            # 圆角方块
            qx = abs(px - off - half) - (half - radius)
            qy = abs(py - off - half) - (half - radius)
            d = math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - radius
            a = _cov(d)
            if a <= 0:
                out += b"\x00\x00\x00\x00"
                continue
            t = max(0.0, min(1.0, ((px - off) + (py - off)) / (2 * body)))
            r, g, b = (TOP[i] + (BOTTOM[i] - TOP[i]) * t for i in range(3))

            def over(color, k):
                nonlocal r, g, b
                if k > 0:
                    r, g, b = (r + (color[0] - r) * k, g + (color[1] - g) * k, b + (color[2] - b) * k)

            link = min(_seg_dist(px, py, cx, cy, nx, ny) for nx, ny in nodes) - link_w / 2
            over(WHITE, _cov(link) * 0.9)
            dots = min([math.hypot(px - cx, py - cy) - center_r] +
                       [math.hypot(px - nx, py - ny) - node_r for nx, ny in nodes])
            over(WHITE, _cov(dots))
            if size >= 32:  # 太小时中心点只会糊成一团，省掉
                over(CORE, _cov(math.hypot(px - cx, py - cy) - core_r))
            out += bytes((round(r), round(g), round(b), round(a * 255)))
    return bytes(out)


def png_bytes(size: int, pad: float = 0.0) -> bytes:
    raw, stride = render_rgba(size, pad), size * 4
    rows = b"".join(b"\x00" + raw[y * stride:(y + 1) * stride] for y in range(size))
    chunk = lambda tag, data: (struct.pack(">I", len(data)) + tag + data
                               + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def _bmp(size: int) -> bytes:
    """ICO 内的 BMP：自下而上、BGRA。"""
    raw, stride = render_rgba(size, pad=0.02), size * 4
    rows = []
    for y in range(size - 1, -1, -1):
        row = bytearray(raw[y * stride:(y + 1) * stride])
        row[0::4], row[2::4] = row[2::4], row[0::4]
        rows.append(bytes(row))
    return b"".join(rows)


def build_ico(path: str, sizes=(16, 24, 32, 48, 64, 128, 256)):
    images = []
    for s in sizes:
        if s >= 256:  # 大尺寸直接嵌 PNG，体积小且 Windows Vista+ 都支持
            images.append(png_bytes(s, pad=0.02))
            continue
        data = _bmp(s)
        # BITMAPINFOHEADER，高度写两倍（XOR + AND 掩码）
        hdr = struct.pack("<IiiHHIIiiII", 40, s, s * 2, 1, 32, 0, len(data), 0, 0, 0, 0)
        mask = b"\x00" * (((s + 31) // 32) * 4 * s)
        images.append(hdr + data + mask)

    out = bytearray(struct.pack("<HHH", 0, 1, len(sizes)))
    offset = 6 + 16 * len(sizes)
    for s, img in zip(sizes, images):
        out += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(img), offset)
        offset += len(img)
    for img in images:
        out += img

    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    with open(path, "wb") as f:
        f.write(bytes(out))
    return len(out)


if __name__ == "__main__":
    target = sys.argv[1] if len(sys.argv) > 1 else "packaging/agenthub.ico"
    n = build_ico(target)
    print(f"已生成 {target}（{n} 字节）")
