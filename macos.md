# macOS accessibility tree of the running app, read with the AXUIElement API

## Before: gpui 0.2.2
```
AXWindow/AXStandardWindow "wtm" FOCUSED
  AXButton/AXCloseButton
  AXButton/AXFullScreenButton help="this button also has an action to zoom the window"
    AXGroup
      AXGroup
  AXButton/AXMinimizeButton
```

## After: gpui 0.3.0
```
AXWindow/AXStandardWindow "wtm"
  AXGroup
    AXGroup "wtm"
      AXGroup/AXLandmarkNavigation "Sidebar"
        AXButton "New Worktree"
        AXButton "Search"
        AXButton "Add Repository"
        AXList "Repositories"
          AXStaticText "webshop, ~/.cache/wtm-a11y-demo/code" selected
        AXStaticText value="Hosts"
        AXList "Hosts"
        AXButton "Add Host…"
        AXButton "Settings"
      AXGroup/AXLandmarkMain "Worktrees"
        AXButton "Toggle Sidebar"
        AXStaticText value="webshop"
        AXStaticText value="main"
        AXButton "Open in Editor"
        AXButton "Reload"
        AXButton "Toggle Detail Panel"
        AXStaticText value="4 worktrees"
        AXButton "New Worktree"
        AXButton "Fetch"
        AXButton "Prune…"
        AXRadioGroup "Sort by"
          AXRadioButton "Name" value="1"
          AXRadioButton "Recent" value="0"
          AXRadioButton "Status" value="0"
        AXTextField "Filter worktrees"
        AXList "Worktrees"
          AXCheckBox "Select main" value="1"
          AXStaticText "main, main worktree, clean, ~/.cache/wtm-a11y-demo/code/webshop, 49m" selected FOCUSED
          AXCheckBox "Select docs/readme" value="0"
          AXStaticText "docs/readme, locked, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/docs-readme, 49m"
          AXCheckBox "Select feature/checkout" value="0"
          AXStaticText "feature/checkout, 2 dirty, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/feature-checkout, 49m"
          AXCheckBox "Select fix/login-timeout" value="0"
          AXStaticText "fix/login-timeout, clean, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/fix-login-timeout, 49m"
        AXStaticText value="webshop"
        AXStaticText value="main"
      AXGroup/AXLandmarkComplementary "Details"
        Heading "main, main worktree"
        AXTabGroup "Worktree details"
          AXRadioButton/AXTabButton "Details" value="1"
          AXRadioButton/AXTabButton "Files" value="0"
          AXRadioButton/AXTabButton "Changes (0)" value="0"
        AXGroup/AXTabPanel "Details"
          AXStaticText value="Path: ~/.cache/wtm-a11y-demo/code/webshop"
          AXStaticText value="HEAD: 99fadf0"
          AXStaticText value="Upstream: -"
          AXStaticText value="Remote: -"
          AXStaticText value="Ahead/Behind: no upstream"
          AXStaticText value="Status: clean"
          AXStaticText value="Commit 99fadf0: Start webshop"
  AXButton/AXCloseButton
  AXButton/AXFullScreenButton help="this button also has an action to zoom the window"
    AXGroup
      AXGroup
  AXButton/AXMinimizeButton
```

## What macOS is told while the keyboard moves (the video)
```
FOCUS AXStaticText "docs/readme, locked, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/docs-readme, 47m" selected FOCUSED
FOCUS AXStaticText "feature/checkout, 2 dirty, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/feature-checkout, 48m" selected FOCUSED
FOCUS AXButton "New Worktree" FOCUSED
FOCUS AXButton "Search" FOCUSED
SAYS "New Worktree. in webshop" priority=50
FOCUS AXTextField "Branch" FOCUSED
SAYS "A branch name can't contain spaces." priority=50
FOCUS AXButton "Search" FOCUSED
FOCUS AXStaticText "fix/login-timeout, clean, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/fix-login-timeout, 48m" selected FOCUSED
SAYS "Remove Worktree. fix/login-timeout" priority=50
FOCUS AXButton "Cancel" FOCUSED
FOCUS AXButton "Remove" FOCUSED
FOCUS AXStaticText "fix/login-timeout, clean, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/fix-login-timeout, 48m" selected FOCUSED
SAYS "main, 1 of 25" priority=50
FOCUS AXTextField "Search worktrees and commands" FOCUSED
SAYS "docs/readme, 2 of 25" priority=50
SAYS "feature/checkout, 3 of 25" priority=50
FOCUS AXStaticText "fix/login-timeout, clean, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/fix-login-timeout, 48m" selected FOCUSED
FOCUS AXMenu "Context menu" FOCUSED
FOCUS AXMenuItem "Open in Editor" FOCUSED
FOCUS AXStaticText "fix/login-timeout, clean, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/fix-login-timeout, 48m" selected FOCUSED
FOCUS AXWindow/AXDialog "Settings" FOCUSED
FOCUS AXRadioButton "System" value="1" FOCUSED
FOCUS AXRadioButton "Light" value="0" FOCUSED
```
