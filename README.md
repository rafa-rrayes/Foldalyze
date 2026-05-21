# Foldalyze

A fast folder visualizer with a treemap UI. Scans a directory in parallel, then opens a local web server showing a squarified treemap where every file and folder is sized by its disk footprint.

## Features

- **Fast**: parallel directory walking via `jwalk`.
- **Complete**: includes hidden files, symlinks (as nodes, without descending), sockets, and other special files. No byte is left behind.
- **Accurate size**: uses actual on-disk block allocation (not just logical `len()`), so slack space and filesystem overhead are included. A fixed per-entry overhead is added for inode/dirent costs.
- **Interactive treemap**: click a cell to see details, double-click a folder to enter it, use breadcrumbs to go back up.

## Install

```sh
cargo install --path .
```

Or build locally:

```sh
cargo build --release
./target/release/foldalyze .
```

## Usage

```sh
foldalyze                  # scans current directory
foldalyze /path/to/dir     # scans a specific directory
foldalyze . --port 8080    # custom port
foldalyze . --no-open      # don't auto-open browser
```

When the scan finishes, it prints:

```
results ready to view at localhost:3000
```

Open that URL in your browser (it's opened automatically by default). Press `Ctrl+C` to quit.

## How "size" is computed

For each file: `size = logical_size + (on_disk_blocks * 512 - logical_size) + 256`
(the last 256 bytes is a per-entry inode/directory-entry estimate).

For each directory, `size` is the sum of all children's sizes plus its own per-entry overhead.

On non-Unix platforms, on-disk size is approximated by rounding up to 4KB clusters.

## Notes

- Symlinks are shown as nodes but **not** followed. This avoids infinite loops and double-counting targets.
- Permissions on Unix are shown as octal (e.g. `755`). On Windows they're just `readonly`/`writable`.
- The entire scan is held in memory, but the frontend loads it **lazily, one level at a time**. `/api/scan` returns only the root's direct children (plus stats); drilling into a folder fetches that level from `/api/level?path=…`, and visited levels are cached client-side. This keeps the initial load tiny and fast even for trees with tens of millions of entries — the browser never has to parse the whole tree at once.
