# Diskless Manager design system

The restyle uses the existing instrument-panel identity. The visual refinements are assumed, confirm before shipping.

## World

Boot images, client fleets, storage pools. Operators need to find the current state and the next action quickly.

## Typography

Geist Variable loads locally through `@fontsource-variable/geist` in `src/index.css`, with a sans-serif fallback. Page titles use 30, 38, or 42px at weight 650. Panel titles use 14–16px at weight 600. Labels and dense data use 12–15px. Use tabular figures for metrics and the existing system monospace stack for identifiers and boot traces.

## Color

| Role | Light | Dark |
| --- | --- | --- |
| Workspace `--background` | `#f4f5f7` | `#0f1115` |
| Panel `--card` | `#ffffff` | `#16181e` |
| Muted plane `--muted` | `#eceef2` | `#1c1f26` |
| Main ink `--foreground` | `#16181d` | `#e7e9ee` |
| Secondary ink `--muted-foreground` | `#5b606b` | `#9aa0ac` |
| Violet accent `--primary` | `#4c36c8` | `#b9a5ff` |
| Primary label `--primary-foreground` | `#ffffff` | `#191027` |
| Destructive `--destructive` | `#a32d22` | `#ff7a6b` |
| Graphite rail `--sidebar` | `#15171d` | `#0b0c10` |

Cool neutrals keep dense data legible. Signal violet marks primary actions and the current navigation item. The dark rail anchors both modes and carries through to the sign-in illustration.

## Spacing

Use the 4px Tailwind spacing unit. Neighboring controls sit 4–8px apart, data cells use 12–16px horizontal insets, and panels use 16–20px insets. The workspace uses 16–32px gutters and 24–32px top padding. Compact rows support scanning without losing separation between sections.

## Shape and finish

Use 1px hairlines and flat surfaces. The 10px base radius yields 7.5px control corners and 14px panel corners. Muted header surfaces separate column labels from data. Keep the workspace plain and confine the rack pattern to the sign-in illustration.

## States

Use primary at 90% for primary hover and muted fills for neutral hover. Use the theme ring for keyboard focus and the existing reduced opacity for disabled controls. Keep the existing coarse-pointer control sizing and reduced-motion rules.

## Status and badges

Semantic badge text uses the matching token on its own 10% tint over a panel, with 15% for destructive badges in dark mode. Ratios use sRGB tint compositing over the panel.

| Status | Light text | Light contrast | Dark text | Dark contrast |
| --- | --- | --- | --- | --- |
| Success | `#1b6941` | 5.76:1 | `#4ade80` | 8.38:1 |
| Warning | `#805500` | 5.64:1 | `#f5b942` | 8.30:1 |
| Info | `#1f5fa8` | 5.56:1 | `#7cc4ff` | 7.83:1 |
| Destructive | `#a32d22` | 6.04:1 | `#ff7a6b` | 5.53:1 |

## Components

Use the page header's strong title and hairline to anchor each management view. Use a bordered strip for dashboard metrics with tabular figures and a compact segmented meter. Align card header and body insets. Tables use compact labels on a muted plane and a visible row hover.
