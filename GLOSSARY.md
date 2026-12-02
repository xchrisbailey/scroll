# Scroll

An agentic dashboard application that organizes **Widgets** and **Panes** into isolated **Spaces**.

## Language

**Space**:
A top-level, isolated context (such as `Home` or `Work`) that owns a single **Board** and keeps its dashboard state separate from other spaces.
_Avoid_: Workspace, profile, desktop, tab

**Board**:
The dashboard surface belonging to a **Space** where **Widgets** and **Panes** are arranged.
_Avoid_: Canvas, page, view

**Widget**:
A compact, glanceable card placed on a **Board** that surfaces summary information or status.
_Avoid_: Tile, module, applet

**Pane**:
A rich, interactive surface placed on a **Board** for active work such as an agent session, terminal, or document.
_Avoid_: Panel, window, frame
