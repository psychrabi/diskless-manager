# Diskless Manager design system

The restyle uses the existing instrument-panel identity. The visual refinements are assumed, confirm before shipping.

## World

Boot images, client fleets, storage pools. Operators need to find the current state and the next action quickly.

## Typography

Geist Variable loads locally through `@fontsource-variable/geist` in `src/index.css`, with a sans-serif fallback. Page titles use 30, 38, or 42px at weight 650. Panel titles use 14–16px at weight 600. Labels and dense data use 12–15px. Use tabular figures for metrics and the existing system monospace stack for identifiers and boot traces.

## Color

| Role | Light | Dark |
| --- | --- | --- |
| Workspace `--background` | `#f3f6f9` | `#0e1824` |
| Panel `--card` | `#ffffff` | `#162331` |
| Muted plane `--muted` | `#eaf0f6` | `#1c2b3b` |
| Main ink `--foreground` | `#172739` | `#e7e9ee` |
| Secondary ink `--muted-foreground` | `#506175` | `#a8b8ca` |
| Blue accent `--primary` | `#2455b5` | `#a8c8ff` |
| Primary label `--primary-foreground` | `#ffffff` | `#0e1824` |
| Destructive `--destructive` | `#c0392b` | `#ff7a6b` |
| Navy rail `--sidebar` | `#142439` | `#0a131e` |
| Rail ink `--sidebar-foreground` | `#d7e4f4` | `#cfd3db` |

Cool blue-gray neutrals keep dense data legible. Signal blue marks primary actions and the current navigation item. The navy rail anchors both modes and carries through to the sign-in illustration.

Text contrast on its usual surface: main ink on panel 15.15:1 light and 13.11:1 dark. Secondary ink on panel is 6.35:1 light and 7.87:1 dark, and on the muted plane it is 5.53:1 light and 7.11:1 dark. The primary label on primary is 6.90:1 light and 10.53:1 dark. Rail ink on the rail is 12.15:1 light and 12.44:1 dark.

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
| Success | `#1d7a4a` | 4.66:1 | `#4ade80` | 7.38:1 |
| Warning | `#956100` | 4.60:1 | `#f5b942` | 7.39:1 |
| Info | `#1f5fa8` | 5.56:1 | `#7cc4ff` | 6.90:1 |
| Destructive | `#c0392b` | 4.69:1 | `#ff7a6b` | 4.98:1 |

## Components

Use the page header's strong title and hairline to anchor each management view. Use a bordered strip for dashboard metrics with tabular figures and a compact segmented meter. Align card header and body insets. Tables use compact labels on a muted plane and a visible row hover.
