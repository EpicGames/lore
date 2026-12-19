---
type: improvement
---

- `lore-server`: On Linux, `loreserver` asks the allocator to back its small allocations with
  transparent huge pages when the system's transparent huge page mode is `madvise`, for fewer page
  faults and TLB misses at the cost of more resident memory. The `lore` client and the Lore library
  keep that setting off. A server binary built on the `lore-server` library opts in with
  `lore_server::rpmalloc_enable_thp!()`.
