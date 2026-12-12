---
name: knowledge-graph-canvas
description: Switching from list to graph or narrowing the knowledge pane left a populated graph blank.
---

## Symptom
The full-width graph could show nodes, but switching views with a note selected left the narrow canvas blank, even after refreshing data.

## Cause
Switching views mounted a new canvas without changing the data dependencies of the draw effect. When the effect did run, it added half the viewport to positions already centered in simulation coordinates.

## Fix
Draw on graph mount and observe the canvas's CSS size. Fit simulation bounds once into that viewport and use the same projected coordinates for edges, nodes and pointer hit testing.

## Verification
`src/components/KnowledgePanel.graph.test.tsx` checks the selected-note view switch, redraw after resize and node bounds at 300 and 800 pixels.
