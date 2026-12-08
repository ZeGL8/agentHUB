# -*- coding: utf-8 -*-
"""生成 macOS 的 agenthub.icns：复用 make_icon 的同一份设计。

按 Apple 的图标网格在四周留约 10% 透明边（1024 画布里方块约 824），
与 Dock 里其他应用的视觉大小一致。直接写 ICNS 容器（内嵌 PNG），不依赖 iconutil，
因此在任何系统上都能重新生成。"""

import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from make_icon import png_bytes  # noqa: E402

PAD = 100 / 1024  # Apple 图标网格：1024 画布、824 方块
# ICNS 类型码 → 像素尺寸（全部内嵌 PNG）
TYPES = [
    (b"icp4", 16), (b"icp5", 32), (b"icp6", 64),
    (b"ic07", 128), (b"ic08", 256), (b"ic09", 512), (b"ic10", 1024),
    (b"ic11", 32), (b"ic12", 64), (b"ic13", 256), (b"ic14", 512),
]


def build_icns(out: str) -> int:
    cache = {}
    body = bytearray()
    for code, size in TYPES:
        if size not in cache:
            cache[size] = png_bytes(size, PAD)
        data = cache[size]
        body += code + struct.pack(">I", len(data) + 8) + data
    blob = b"icns" + struct.pack(">I", len(body) + 8) + bytes(body)
    with open(out, "wb") as f:
        f.write(blob)
    return len(blob)


if __name__ == "__main__":
    target = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
        os.path.dirname(os.path.abspath(__file__)), "agenthub.icns")
    print(f"已生成 {target}（{build_icns(target)} 字节）")
