---
name: translated-overview-loses-map
description: 翻译 OVERVIEW.md 的标题后，原有区域条目不再报告失效路径或缺失卡片。
---

## Symptom
只改概览标题、不改地图行，doctor 却跳过整份概览，不再检查路径或卡片。

## Cause
旧解析器用两个固定标题决定何时读地图；标题不匹配时，即使条目格式正确也拒绝概览。

## Fix
按列表行的路径和箭头目标识别条目，不按标题识别。保留行号供渲染使用；代码围栏里的示例和目标不是卡片的箭头正文不参与检查。

## Verification
`map_items_need_no_specific_heading_and_only_items_get_stale_marks` 用同一段正文分别检查德语标题和无标题两种情况。缺失路径和卡片的诊断出现在对应地图行，旁边的正文和围栏示例保持原样。
