# Keys and commands

turbobook has three places where keys mean different things: the splash screen, the notebook (moving between cells), and the editor inside a cell.

## Splash screen

You see this when you start `turbobook` without a file.

| Key | Action |
|-----|--------|
| `n` | New notebook |
| `j` / `k` (or arrows) | Move through recent notebooks |
| `Enter` or `o` | Open the selected notebook |
| `q` | Quit |

## Between cells

| Key | Action |
|-----|--------|
| `j` / `k` (or arrows) | Move focus down / up |
| `Enter` | Edit the focused cell (opens in vim normal mode) |
| `Ctrl+Enter` | Run the focused cell |
| `a` / `b` | Add a cell below / above and start typing |
| `dd` | Delete the focused cell |
| `:` | Command line |
| `Ctrl+C` | Quit. With unsaved changes it asks first: `y` saves and quits, `n` quits, `c` or `Esc` cancels. It does not stop a running cell, and there is no interrupt key yet |

## Inside a cell

Normal mode works like vim. `Esc` returns to normal mode, and `Ctrl+D` in normal mode leaves the cell. `Ctrl+Enter` runs the cell from normal, insert or visual mode.

| Group | Keys |
|-------|------|
| Motions | `h` `j` `k` `l` `w` `b` `e` `W` `B` `E` `0` `^` `$` `gg` `G` `{` `}` |
| Operators | `d` `c` `y` with a count and any motion, plus `dd` `cc` `yy` `D` `C` `Y` |
| Find and till | `f` `F` `t` `T` and a character, then `;` / `,` to repeat |
| Insert | `i` `a` `I` `A` `o` `O` |
| Visual | `v` for characters, `V` for lines, then an operator |
| Edit | `x` `r` `~` `J` `p` `P` |
| Search | `/` forward, `?` backward, `n` / `N` to step through matches |
| Insert-mode editing | `Ctrl+W` deletes the word before the cursor, `Ctrl+U` deletes to the start of the line |

Some terminals can't send `Ctrl+Enter` as its own key. `Ctrl+J` does the same thing.

Not in yet: undo, text objects (`iw`, `ip` and so on), and `.` repeat.

## Commands

Type `:` from the notebook or from normal mode inside a cell, then the command and `Enter`.

| Command | Action |
|---------|--------|
| `:w` | Save, including cell outputs |
| `:w path.tb` | Save to a new path |
| `:wq` | Save and quit |
| `:q` | Quit (refuses if there are unsaved changes) |
| `:q!` | Quit without saving |
| `:e path.tb` | Open another notebook |
| `:new` | Start a new, empty notebook |
