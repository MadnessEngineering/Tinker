#!/usr/bin/env python3
"""Generate assets/icons/tinker.svg (palette from madnessinteractive.cc).

    python3 assets/icons/make_icon.py assets/icons/tinker.svg
    rsvg-convert -w 1024 -h 1024 assets/icons/tinker.svg -o assets/icons/tinker-1024.png
"""
import math, sys
cx = cy = 512
teeth, r_out, r_root = 12, 320, 268
# Gear outline: each tooth a trapezoid (narrower at the tip), valleys on the root circle.
pts = []
step = 2 * math.pi / teeth
offset = -math.pi / 2 - 0.25 * step   # centre tooth 0 at 12 o'clock
for i in range(teeth):
    a0 = offset + step * i
    for frac, r in [(0.00, r_root), (0.09, r_out), (0.41, r_out), (0.50, r_root)]:
        a = a0 + frac * step
        pts.append((cx + r * math.cos(a), cy + r * math.sin(a)))
    for k in range(1, 6):   # valley follows the root circle
        a = a0 + (0.50 + 0.10 * k) * step
        pts.append((cx + r_root * math.cos(a), cy + r_root * math.sin(a)))
gear = "M " + " L ".join(f"{x:.1f},{y:.1f}" for x, y in pts) + " Z"

def ellipse(rx, ry, rot=0):
    return f'<ellipse cx="{cx}" cy="{cy}" rx="{rx}" ry="{ry}" transform="rotate({rot} {cx} {cy})"/>'

globe_r = 158
meridians = "".join(ellipse(globe_r * k, globe_r) for k in (0.33, 0.7))
parallels = "".join(
    f'<line x1="{cx - math.sqrt(globe_r**2 - (globe_r*f)**2):.1f}" y1="{cy + globe_r*f:.1f}" '
    f'x2="{cx + math.sqrt(globe_r**2 - (globe_r*f)**2):.1f}" y2="{cy + globe_r*f:.1f}"/>'
    for f in (-0.55, 0.0, 0.55))

# Spark: four-point star, top-right of the gear.
sx, sy, s = 808, 238, 40
spark = (f"M {sx},{sy-s} Q {sx+8},{sy-8} {sx+s},{sy} Q {sx+8},{sy+8} {sx},{sy+s} "
         f"Q {sx-8},{sy+8} {sx-s},{sy} Q {sx-8},{sy-8} {sx},{sy-s} Z")

svg = f'''<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#1c1048"/>
      <stop offset="0.55" stop-color="#0b0820"/>
      <stop offset="1" stop-color="#050510"/>
    </linearGradient>
    <radialGradient id="glow" cx="0.5" cy="0.5" r="0.5">
      <stop offset="0" stop-color="#7c4dff" stop-opacity="0.45"/>
      <stop offset="1" stop-color="#7c4dff" stop-opacity="0"/>
    </radialGradient>
    <linearGradient id="gear" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#b79bff"/>
      <stop offset="0.5" stop-color="#936bff"/>
      <stop offset="1" stop-color="#5a2fd0"/>
    </linearGradient>
    <radialGradient id="lens" cx="0.42" cy="0.38" r="0.75">
      <stop offset="0" stop-color="#14203a"/>
      <stop offset="1" stop-color="#03040c"/>
    </radialGradient>
    <filter id="soft" x="-20%" y="-20%" width="140%" height="140%">
      <feGaussianBlur stdDeviation="10"/>
    </filter>
    <filter id="shadow" x="-20%" y="-20%" width="140%" height="140%">
      <feGaussianBlur stdDeviation="16"/>
    </filter>
    <clipPath id="globeClip"><circle cx="{cx}" cy="{cy}" r="{globe_r}"/></clipPath>
  </defs>

  <!-- macOS icon body: 824pt rounded square on the 1024 grid -->
  <rect x="108" y="122" width="808" height="808" rx="182" fill="#000" opacity="0.45" filter="url(#shadow)"/>
  <rect x="100" y="100" width="824" height="824" rx="186" fill="url(#bg)"/>
  <rect x="100.5" y="100.5" width="823" height="823" rx="186" fill="none" stroke="#7c4dff" stroke-opacity="0.35" stroke-width="3"/>
  <circle cx="{cx}" cy="{cy}" r="360" fill="url(#glow)"/>

  <!-- gear -->
  <path d="{gear}" fill="url(#gear)" stroke="#2a1470" stroke-width="6" stroke-linejoin="round"/>
  <path d="{gear}" fill="none" stroke="#e2d6ff" stroke-opacity="0.35" stroke-width="3" transform="translate(0,-3)"/>

  <!-- neon ring + lens -->
  <circle cx="{cx}" cy="{cy}" r="196" fill="#0a0618"/>
  <circle cx="{cx}" cy="{cy}" r="184" fill="none" stroke="#00ff88" stroke-width="14" filter="url(#soft)" opacity="0.9"/>
  <circle cx="{cx}" cy="{cy}" r="184" fill="none" stroke="#00ff88" stroke-width="8"/>
  <circle cx="{cx}" cy="{cy}" r="{globe_r}" fill="url(#lens)"/>

  <!-- wireframe globe -->
  <g clip-path="url(#globeClip)" fill="none" stroke="#00d4ff" stroke-width="7" stroke-linecap="round" opacity="0.95">
    {meridians}
    <line x1="{cx}" y1="{cy-globe_r}" x2="{cx}" y2="{cy+globe_r}"/>
    {parallels}
  </g>
  <circle cx="{cx}" cy="{cy}" r="{globe_r}" fill="none" stroke="#40c4ff" stroke-width="8"/>
  <ellipse cx="{cx-52}" cy="{cy-70}" rx="62" ry="34" fill="#ffffff" opacity="0.10" transform="rotate(-30 {cx-52} {cy-70})"/>

  <!-- spark -->
  <path d="{spark}" fill="#00ff88" filter="url(#soft)" opacity="0.8"/>
  <path d="{spark}" fill="#eafff4"/>
</svg>'''
open(sys.argv[1], "w").write(svg)
