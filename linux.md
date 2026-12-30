# Linux: AT-SPI tree and events, as Orca receives them (Ubuntu 24.04, X11)
```
application "wtm-gui"
  frame "wtm"
    embedded "wtm"
      landmark "Sidebar"
        push button "New Worktree"
        push button "Search"
        push button "Add Repository"
        list box "Repositories"
          list item "webshop, ~/.cache/wtm-a11y-demo/code" selected
        label "Hosts"
        push button "Add Host…"
        push button "Settings"
      landmark "Worktrees"
        push button "Toggle Sidebar"
        label "webshop"
        label "main"
        push button "Open in Editor"
        push button "Reload"
        push button "Toggle Detail Panel"
        label "4 worktrees"
        push button "New Worktree"
        push button "Fetch"
        push button "Prune…"
        panel "Sort by"
          radio button "Name" checked
          radio button "Recent"
          radio button "Status"
        entry "Filter worktrees" text=""
        list box "Worktrees"
          check box "Select main" checked
          list item "main, main worktree, clean, ~/.cache/wtm-a11y-demo/code/webshop, 1m" focused selected
          check box "Select docs/readme"
          list item "docs/readme, locked, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/docs-readme, 1m"
          check box "Select feature/checkout"
          list item "feature/checkout, 2 dirty, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/feature-checkout, 1m"
          check box "Select fix/login-timeout"
          list item "fix/login-timeout, clean, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/fix-login-timeout, 1m"
        label "webshop"
        label "main"
      landmark "Details"
        heading "main, main worktree"
        page tab list "Worktree details"
          page tab "Details" selected
          page tab "Files"
          page tab "Changes (0)"
        scroll pane "Details"
          label "Path: ~/.cache/wtm-a11y-demo/code/webshop"
          label "HEAD: 1cd5d81"
          label "Upstream: -"
          label "Remote: -"
          label "Ahead/Behind: no upstream"
          label "Status: clean"
          label "Commit 1cd5d81: Start webshop"
==== EVENTS
key Down
FOCUS list item "docs/readme, locked, new, ~/.cache/wtm-a11y-demo/code/webshop-worktrees/docs-readme, 1m" focused selected
key Tab
FOCUS push button "New Worktree" focused
key Tab
FOCUS push button "Search" focused
key super+n
SAYS New Worktree. in webshop
FOCUS entry "Branch" text="" focused
key b
key a
key d
key space
key x
SAYS A branch name can't contain spaces.
key Escape
SAYS 4 worktrees
FOCUS push button "Search" focused
key super+k
SAYS main, 1 of 25
FOCUS entry "Search worktrees and commands" text="" focused
key Down
SAYS docs/readme, 2 of 25
key Escape
SAYS 4 worktrees
FOCUS push button "Search" focused
key shift+F10
FOCUS menu "Context menu" focused
key Down
FOCUS menu item "Open in Editor" focused
key Escape
SAYS 4 worktrees
FOCUS push button "Search" focused
key super+BackSpace
SAYS Remove Worktree. docs/readme
FOCUS push button "Cancel" focused
key Tab
FOCUS push button "Remove" focused
key Escape
SAYS 4 worktrees
FOCUS push button "Search" focused
```
