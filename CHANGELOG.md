# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.4] - 2026-12-16

### Added
- **PDF Dark Mode**: The internal PDF viewer can now render pages in a dark theme that keeps colors intact (blue curves stay blue, red stays red). Press `d` in the full-screen viewer or the Projects PDF preview to toggle it, or use the new *Internal PDF Dark Mode* switch in Settings → General (`pdf_dark_mode` in `config.toml`). Toggling is instant and does not re-render the PDF.

### Fixed
- **Blank PDF Areas While Scrolling**: Fixed parts of a PDF disappearing while scrolling in the internal viewer. The terminal was silently dropping page images once its image memory filled up. Papr now uploads pages in tiles and keeps terminal image memory under 200 MiB, with the same smooth scrolling.

## [0.1.3]

### Added
- **Online Sync**: Library papers and their metadata are now synced to GitHub, so that all papers stay synchronized when a user downloads *Papr* on a new machine.
- **PDF Highlighting**: Added in-PDF highlighting and erasing in the internal PDF viewer (`p` to toggle highlight mode, `e` to toggle eraser mode, mouse drag to draw or erase), with highlights automatically persisted across sessions.
- **Typst CLI Compilation**: Added `papr compile <TYPST-FILE>` to compile standalone `.typ` files to PDF using Papr's embedded Typst compiler.
- **Project Type Labels**: Projects in the project list now display whether they are `[Typst]` or `[LaTeX]` projects.

### Changed
- **PDF Reading**: Papr now tracks the page and scroll position where you left off so that reopening a paper resumes from that exact spot. Additionally, papers in the reading queue are now removed only once the user reaches the last page, rather than just opening the paper.
- **Project Closing Shortcut**: Pressing `q` while inside an open project now closes the project instead of quitting Papr.

### Fixed
- **Reading Status & Mark Unread**: Fixed reading status transitions for queued papers (distinguishing `queued` from `queued & reading`) and fixed pressing `u` to mark a paper unread so it resets saved reading progress back to page 1.

### Performance
- **Dashboard Loading**: Added per-keyword SQLite caching for daily dashboard feeds to speed up dashboard loading.

## [0.1.2]

### Added
- **Transparent Mode**: Added support for transparent UI mode to enhance the application's visual appearance and aesthetics.
- **Paper Sorting**: Added sorting options in the Library, Groups, and Authors sections, allowing papers to be ordered by newest first, oldest first, or download date.
- **Publication Dates**: Added publication dates to paper listings, making it easier to identify and browse papers based on when they were published.
- **arXiv Paper CLI Download**: Added `papr download <ARXIV-ID>` to download papers using modern or legacy arXiv identifiers, URLs, or Markdown-formatted links, featuring duplicate detection, safe atomic file transfer, and automatic library indexing.

### Changed
- **Help Window**: Redesigned and improved the help pop-up window for a clearer, more intuitive user experience.
- **Configured CLI Paths**: `papr paths` now reports the configured `download_path`, `projects_directory`, and `library_folders` defined in `config.toml`, falling back to platform defaults when unset.

### Removed
- **CLI Commands**: Removed CLI subcommands `papr index`, `papr completions`, and `papr plugins` while preserving underlying library indexing and plugin execution capabilities.

### Fixed
- **Symlinked Path Reconciliation**: Resolved collection reconciliation and path comparisons on platforms with symlinked library paths (e.g., macOS `/var` -> `/private/var`).
- **Online Paper Links**: Fixed an issue where pressing 'o' to view papers online failed after metadata enrichment replaced arXiv identifiers with DOIs, and added automatic fallback to DOI URLs.
- **Scrolling**: Scrolling of PDFs in internal PDF viewer (which is inside the terminal, enabled by kitty) is now at par with scrolling on a native PDF viewer.

## [0.1.1] - 2026-08-11

### Added
- **Typst Integration**: Added Typst compiler support as default and in-built functionality.
- **Enhanced Citation Workflow**:
  - Imprt citations directly from online & local library into a project's BibTeX file using `Ctrl + F`.
  - Citation autocomplete now displays paper titles instead of raw BibTeX keys.
  - Citation importer modal displays author names while preserving author ordering.
- **Dashboard Paper Tracking**: Dashboard tracks displayed papers over a 7-day window to guarantee unique paper recommendations.
- **Localized Timestamps**: Rendered user-visible timestamps in the local system timezone instead of UTC.

### Changed
- **Architecture Refactoring**: Cleanly separated `papr-core` backend logic from TUI presentation layers.
- **Vim Motions & Editor**: Expanded Vim motion navigation and improved editor key bindings.

### Fixed
- **PDF Navigation**: Smoother PDF document scrolling performance.
- **Rendering & Graphics**: Resolved UI modal rendering glitches, PDF viewport alignment, and Kitty terminal graphics protocol compatibility.
- **Feed Caching**: Prevented empty feed responses from being saved as valid cache entries.

### Performance
- Optimized workspace memory utilization and resource footprint.

## [0.1.0] - 2026-02-01

### Added
- Initial public release of Papr.
