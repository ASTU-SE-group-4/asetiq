# ADR: Performance Targets, Capacity, and Minimum Hardware (#66)

> Traceability: `NFR-11`, `SRS 7.2`, `SRS Appendix A (items 2, 3, 4)`

## Status
Proposed (pending final team sign-off and GPU-enabled hardware run)

## Proposed Numeric Targets
- **Library capacity:** 50,000 items target (100,000 capacity)
- **App start (indexed):** <= 3 s
- **Gallery first screen (cached thumbnails):** <= 1 s
- **Keyword search / filter (p95):** <= 500 ms
- **Semantic search (p95, model loaded):** <= 3 s
- **Import without AI:** >= 300 images/min (<= 12 MP JPEG on SSD)
- **CPU AI analysis:** <= 30 s/image
- **Memory footprint:** <= 300 MB browsing in Lightweight Mode; <= 2 GB during AI processing (one heavy model loaded at a time)

## Minimum Hardware
- **OS:** 64-bit Windows 10/11
- **CPU:** Dual-core x86-64
- **RAM:** 4 GB
- **Disk:** 2 GB free disk space (plus library media/backups)
- **GPU:** Optional (CPU fallback supported per `FR-31`)

## Repeatable Benchmark Command
Run the synthetic benchmark harness unit test via:
```powershell
cargo test benchmark::tests::benchmark_harness_runs_repeatably_within_targets
```
