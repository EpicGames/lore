/* rpmalloc.h  -  Memory allocator  -  2016-2024 Mattias Jansson
 *
 * SPDX-FileCopyrightText: 2016-2024 Mattias Jansson
 * SPDX-License-Identifier: Unlicense OR MIT
 *
 * This library provides a cross-platform lock free thread caching malloc
 * implementation in C11. The latest source code is always available at
 *
 * https://github.com/mjansson/rpmalloc
 *
 * This library is put in the public domain; you can redistribute it and/or
 * modify it without any restrictions. Or, if you choose, you can use it under
 * the MIT license.
 *
 */

#pragma once

//! rpmalloc version. RPMALLOC_VERSION is a human-readable string and may carry a pre-release
//  suffix such as "-rc1". RPMALLOC_VERSION_NUMBER is a monotonic integer for comparisons,
//  computed as major*10000 + minor*100 + patch (pre-release suffixes are not encoded).
#define RPMALLOC_VERSION "2.1.0"
#define RPMALLOC_VERSION_MAJOR 2
#define RPMALLOC_VERSION_MINOR 1
#define RPMALLOC_VERSION_PATCH 0
#define RPMALLOC_VERSION_NUMBER (RPMALLOC_VERSION_MAJOR * 10000 + RPMALLOC_VERSION_MINOR * 100 + RPMALLOC_VERSION_PATCH)

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define RPMALLOC_CACHE_LINE_SIZE 64
#if defined(__clang__) || defined(__GNUC__)
#define RPMALLOC_EXPORT __attribute__((visibility("default")))
#define RPMALLOC_RESTRICT __restrict
#define RPMALLOC_ALLOCATOR
#define RPMALLOC_CACHE_ALIGNED __attribute__((aligned(RPMALLOC_CACHE_LINE_SIZE)))
// GCC has supported __malloc__ and alloc_size since 4.3, older compilers get no attributes
#if (defined(__clang_major__) && (__clang_major__ < 4)) || \
    (!defined(__clang_major__) && defined(__GNUC__) && ((__GNUC__ < 4) || ((__GNUC__ == 4) && (__GNUC_MINOR__ < 3))))
#define RPMALLOC_ATTRIB_MALLOC
#define RPMALLOC_ATTRIB_ALLOC_SIZE(size)
#define RPMALLOC_ATTRIB_ALLOC_SIZE2(count, size)
#else
#define RPMALLOC_ATTRIB_MALLOC __attribute__((__malloc__))
#define RPMALLOC_ATTRIB_ALLOC_SIZE(size) __attribute__((alloc_size(size)))
#define RPMALLOC_ATTRIB_ALLOC_SIZE2(count, size) __attribute__((alloc_size(count, size)))
#endif
#define RPMALLOC_CDECL
#elif defined(_MSC_VER)
#define RPMALLOC_EXPORT
#define RPMALLOC_RESTRICT __declspec(restrict)
#define RPMALLOC_ALLOCATOR __declspec(allocator) __declspec(restrict)
#define RPMALLOC_CACHE_ALIGNED __declspec(align(RPMALLOC_CACHE_LINE_SIZE))
#define RPMALLOC_ATTRIB_MALLOC
#define RPMALLOC_ATTRIB_ALLOC_SIZE(size)
#define RPMALLOC_ATTRIB_ALLOC_SIZE2(count, size)
#define RPMALLOC_CDECL __cdecl
#else
#define RPMALLOC_EXPORT
#define RPMALLOC_RESTRICT
#define RPMALLOC_ALLOCATOR
// C11 alignment, glibc defines __attribute__ away for compilers it does not know
#define RPMALLOC_CACHE_ALIGNED _Alignas(RPMALLOC_CACHE_LINE_SIZE)
#define RPMALLOC_ATTRIB_MALLOC
#define RPMALLOC_ATTRIB_ALLOC_SIZE(size)
#define RPMALLOC_ATTRIB_ALLOC_SIZE2(count, size)
#define RPMALLOC_CDECL
#endif

//! Alignment limit of the aligned allocation and reallocation functions. An alignment of zero is no alignment, the
//  natural 16 byte alignment of every block. The functions fail and set errno to EINVAL for an alignment that is not a
//  power of two, in every build, or is this value or larger, also with a size above PTRDIFF_MAX, which fails with
//  ENOMEM on its own: the alignment error wins. rpposix_memalign returns EINVAL for an alignment that is not a power of
//  two multiple of sizeof(void*), zero included, and ENOMEM for an alignment of this value or larger
#define RPMALLOC_MAX_ALIGNMENT (256 * 1024)

//! Define RPMALLOC_FIRST_CLASS_HEAPS to non-zero to enable heap based API (rpmalloc_heap_* functions).
#ifndef RPMALLOC_FIRST_CLASS_HEAPS
#define RPMALLOC_FIRST_CLASS_HEAPS 0
#endif

//! Define RPMALLOC_HEAP_STATISTICS to non-zero to enable heap statistics gathering, see rpmalloc_heap_statistics
//  (which needs RPMALLOC_FIRST_CLASS_HEAPS).
#ifndef RPMALLOC_HEAP_STATISTICS
#define RPMALLOC_HEAP_STATISTICS 0
#endif

//! Flag to rpaligned_realloc, rpmalloc_heap_realloc and rpmalloc_heap_aligned_realloc to not preserve content in
//  reallocation
#define RPMALLOC_NO_PRESERVE 1
//! Flag to the same functions to fail and return null pointer where the reallocation would need a new block, as when
//  the new size does not fit the block, in which case the original pointer is still valid (just like a call to realloc
//  which fails to allocate a new block). A huge block at its block start still grows in place within its mapping. With
//  no alignment or one of up to 256 bytes a huge block is kept for any size up to its capacity, its usable size from
//  its block start: a huge block realigned within its mapping, as rpaligned_alloc returns for a larger alignment, may
//  come back at its block start, at a different address with its content moved there, so always use the returned
//  pointer. A larger alignment keeps only a block aligned to it, for a size up to its usable size. A huge block kept
//  for less than half its size is shrunk in place, decommitting its tail.
#define RPMALLOC_GROW_OR_FAIL 2

//! Decommit policies of the free pages of a heap, see rpmalloc_thread_set_decommit_policy and
//  rpmalloc_heap_set_decommit_policy. Default: free pages beyond a few kept for reuse are decommitted once unused
//  through the decommit delay, or right away beyond a hard limit
#define RPMALLOC_DECOMMIT_DEFAULT 0
//! Free pages are kept committed, until a collect, trim or reap of the heap or its release
#define RPMALLOC_DECOMMIT_OFF 1
//! Free pages beyond the few kept for reuse are decommitted as they are freed, with one decommit call per
//  freed page. Lowest memory use, highest system call cost for heaps with frequent page churn
#define RPMALLOC_DECOMMIT_IMMEDIATE 2

//! Huge page modes of the huge blocks of a heap, see rpmalloc_heap_set_huge_pages. Default: as the process
//  configuration (enable_thp and the system transparent huge page mode)
#define RPMALLOC_HUGE_PAGES_DEFAULT 0
//! Huge blocks are advised to be backed by transparent huge pages where the system supports them
#define RPMALLOC_HUGE_PAGES_ON 1
//! Huge blocks are not backed by transparent huge pages, advised against them if the system mode is "always"
#define RPMALLOC_HUGE_PAGES_OFF 2

//! Global statistics, see rpmalloc_global_statistics. The counters of mapped, committed, decommitted and active memory
//  count the memory of the default memory interface only. Committed and active memory is counted as the library
//  commits it, so the memory of mappings committed in full when mapped (disable_decommit) is not counted
typedef struct rpmalloc_global_statistics_t {
	//! Current amount of virtual memory mapped, all of which might not have been committed (only if
	//  ENABLE_STATISTICS=1)
	size_t mapped;
	//! Peak amount of virtual memory mapped, all of which might not have been committed (only if ENABLE_STATISTICS=1)
	size_t mapped_peak;
	//! Running counter of total amount of memory committed (only if ENABLE_STATISTICS=1)
	size_t committed;
	//! Running counter of total amount of memory decommitted (only if ENABLE_STATISTICS=1)
	size_t decommitted;
	//! Current amount of virtual memory active and committed: the memory committed on demand through the default
	//  memory interface and not decommitted or unmapped since. Zero when decommit is disabled, memory of other memory
	//  interfaces is not counted (only if ENABLE_STATISTICS=1)
	size_t active;
	//! Peak amount of virtual memory active and committed, counted as active is (only if ENABLE_STATISTICS=1)
	size_t active_peak;
	//! Current amount of memory allocated in huge block allocations, i.e blocks above the
	//  largest size class (only if ENABLE_STATISTICS=1)
	size_t huge_alloc;
	//! Peak amount of memory allocated in huge block allocations, i.e blocks above the
	//  largest size class (only if ENABLE_STATISTICS=1)
	size_t huge_alloc_peak;
	//! Current number of heaps in use, thread and first class heaps (only if ENABLE_STATISTICS=1)
	size_t heap_count;
} rpmalloc_global_statistics_t;

//! Statistics of the heap of the calling thread, see rpmalloc_thread_statistics
typedef struct rpmalloc_thread_statistics_t {
	//! Current number of bytes available in thread size class caches (only if ENABLE_STATISTICS=1)
	size_t sizecache;
	//! Current number of bytes in free pages the thread heap keeps committed (only if ENABLE_STATISTICS=1)
	size_t spancache;
	//! Per page type span statistics, indexed by page type (small, medium-small, medium-large,
	//  large, huge) (only if ENABLE_STATISTICS=1)
	struct {
		//! Number of spans of this page type the thread heap holds. For huge blocks the number of huge blocks the
		//  heap allocated and no thread has freed yet, including those of an earlier thread or first class heap
		//  owner of the heap
		size_t current;
		//! Number of spans of this page type the thread heap mapped, not counting huge blocks reusing a mapping
		//  from the huge block cache
		size_t map_calls;
	} span_use[5];
	//! Per size class statistics of the thread heap, indexed by size class (only if ENABLE_STATISTICS=1)
	struct {
		//! Current number of allocations
		size_t alloc_current;
		//! Peak number of allocations
		size_t alloc_peak;
		//! Total number of allocations
		size_t alloc_total;
		//! Total number of frees
		size_t free_total;
	} size_use[128];
} rpmalloc_thread_statistics_t;

typedef struct rpmalloc_interface_t {
	//! Map memory pages for the given number of bytes. The returned address MUST be aligned to the given alignment,
	//  which will always be either 0 or the span size (256MiB). The function can store an alignment offset in the
	//  offset variable in case it performs alignment and the returned pointer is offset from the actual start of the
	//  memory region due to this alignment. This alignment offset will be passed to the memory unmap function. The
	//  function must store the size of the mapped region in the mapped_size variable: the region starts offset bytes
	//  before the returned pointer and spans at least offset plus size bytes. The whole region must be usable, as huge
	//  block mappings are reused and grown in place within it, committing pages with the memory commit function. The
	//  mapped size will also be passed to the memory unmap function once the entire mapped region is ready to be
	//  released. The mapped memory must read as zero, as freshly mapped pages do, since the library keeps its own
	//  structures in it. If you set a memory_map function, you must also set a memory_unmap function or else the
	//  default implementation will be used for both and for the commit functions. This function must be thread safe,
	//  it can be called by multiple threads simultaneously.
	void* (*memory_map)(size_t size, size_t alignment, size_t* offset, size_t* mapped_size);
	//! Commit a range of memory pages. Return non-zero if the operation failed and the address range could not be
	//  committed. Unless both memory_commit and memory_decommit are set, memory is used as mapped and never
	//  decommitted.
	int (*memory_commit)(void* address, size_t size);
	//! Decommit a range of memory pages. Return non-zero if the operation failed and the address range could not be
	//  decommitted. The pages may keep their content, zeroed allocations take recommitted pages as zero only with the
	//  default implementation.
	int (*memory_decommit)(void* address, size_t size);
	//! Unmap a whole region mapped by memory_map, given the pointer memory_map returned and the offset and mapped size
	//  it stored: the region starts offset bytes before address and spans mapped_size bytes. If you set a memory_unmap
	//  function, you must also set a memory_map function or else the default implementation will be used for both and
	//  for the commit functions. This function must be thread safe, it can be called by multiple threads
	//  simultaneously.
	void (*memory_unmap)(void* address, size_t offset, size_t mapped_size);
	//! Called when a call to map memory pages fails (out of memory). If this callback is not set or returns zero the
	//  library will return a null pointer in the allocation call. If this callback returns non-zero the map call will
	//  be retried. The argument passed is the number of bytes that was requested in the map call, including the
	//  padding of a mapping over-allocated for its alignment. Only used if the default system memory map function is
	//  used (memory_map callback is not set), which also calls it when a commit fails (on Windows, and on Linux with
	//  reserve_only), with the number of bytes to commit, retrying the commit if it returns non-zero. Not called for a
	//  map or commit whose failure the library recovers from, as the target of a huge block reallocation moved with
	//  mremap or the room for further growth a reallocation asks for, which then falls back to one that is reported. If
	//  it is not set, a failed map asserts with ENABLE_ASSERTS.
	int (*map_fail_callback)(size_t size);
	//! Called when an assert fails in a build with ENABLE_ASSERTS, in place of the standard assert(), with the assert
	//  message, the failed condition and the source file and line. If it returns, the library continues past the
	//  failed check as a build without asserts would. It can be called inside the allocator, holding locks or while
	//  mapping memory, so it must not call into rpmalloc, which with the standard library override includes anything
	//  that allocates, such as printf. Only the callback of the global memory interface is called, asserts failing
	//  before the first initialization call the standard assert(), and after a finalize the callback of the latest
	//  initialization is still called
	void (*error_callback)(const char* message);
} rpmalloc_interface_t;

typedef struct rpmalloc_config_t {
	//! Size of memory pages. The page size MUST be a power of two. All memory mapping
	//  requests to memory_map will be made with size set to a multiple of the page size.
	//  Only used when a memory interface is passed and if not smaller than the OS page size,
	//  otherwise, as when set to 0, the OS page size is used (the huge page size if huge
	//  pages are used). After initialization the config value reflects the page size in use.
	size_t page_size;
	//! Enable use of large/huge pages. If this flag is set to non-zero the allocator detects
	//  the huge page support and huge page size of the system, and initialization fails if
	//  huge pages are not available. The page size is then the huge page size, see page_size.
	//  On Windows huge pages cannot be decommitted and disable_decommit is set. After
	//  initialization the config value reflects if huge pages are used.
	//  For Windows, see https://docs.microsoft.com/en-us/windows/desktop/memory/large-page-support
	//  For Linux, see https://www.kernel.org/doc/Documentation/vm/hugetlbpage.txt
	int enable_huge_pages;
	//! Enable use of transparent huge pages for small page spans when the system only backs
	//  memory mappings advised to be by huge pages (transparent huge page mode "madvise"),
	//  without requiring a preallocated huge page pool. Huge blocks use them in this mode
	//  also when not set, unless disable_thp is set. Unlike enable_huge_pages this does not
	//  affect page size or accounting, and unused memory ranges can still be decommitted.
	//  When the system backs every mapping by huge pages (mode "always") they are used
	//  regardless, except for small page spans with a huge page as large as a span, and
	//  the allocator advises the mappings where huge pages would keep partially used memory
	//  resident not to be backed by them. Use disable_thp to opt out. Ignored if
	//  enable_huge_pages is in effect or if the platform has no transparent huge page
	//  support (currently implemented for Linux and Android only).
	//  Set by the build option ENABLE_THP (default 0) when no configuration is passed.
	//  After initialization the config value reflects if transparent huge pages are used
	//  for small page spans, which they are not if a huge page is as large as a span (256MiB)
	//  or larger, as the 512MiB huge pages of systems with 64KiB base pages.
	int enable_thp;
	//! Disable decommitting unused pages. If set to non-zero, mappings are committed in full
	//  when mapped and free pages are kept committed (rpmalloc_thread_trim can still release
	//  their physical memory), and reserve_only is ignored. Set by the allocator when huge
	//  pages cannot be decommitted (Windows, older Linux kernels), and in builds with
	//  ENABLE_DECOMMIT=0.
	int disable_decommit;
	//! Name of the memory mappings for systems supporting it (Linux), to be able to distinguish
	//  among anonymous regions. Default memory interface only, the string must stay valid
	//  while the allocator maps memory.
	const char* page_name;
	//! Name of the memory mappings instead of page_name when huge pages are used.
	const char* huge_page_name;
	//! Unmap all memory on finalize if set to 1, every block still allocated included, after
	//  which no block may be used. Huge blocks a thread heap or a released first class heap
	//  allocated in an earlier initialization without it are not tracked and stay mapped.
	//  Normally you can let the OS unmap all pages when process exits, but if using rpmalloc
	//  in a dynamic library you might want to unmap all pages when the dynamic library
	//  unloads to avoid process memory leaks and bloat.
	//  NOTE: this is ignored when rpmalloc is built with ENABLE_OVERRIDE, because the standard
	//  library override makes rpmalloc the backing store for the C runtime's own allocations
	//  (for example per-thread TLS). Returning all mappings to the OS while the process keeps
	//  running would unmap memory the runtime still uses. Only honored without the override.
	int unmap_on_finalize;
#if defined(__linux__) || defined(__ANDROID__)
	//! Disable transparent huge pages for the process on Linux, rather than system wide (done
	//  via /sys/kernel/mm/transparent_hugepage/enabled), including in mode "always" where the
	//  allocator otherwise uses and manages them. Child processes inherit the setting. Huge pages
	//  trade memory, as partially used huge pages stay resident, and page fault latency for fewer
	//  page faults and TLB misses.
	int disable_thp;
#endif
	//! Map the address range of spans and huge blocks reserve-only, without access, and commit their pages as they
	//  are used by changing their protection. On Linux, where mapped memory is otherwise committed at map time, this
	//  keeps the never used part of spans out of the commit charge under strict overcommit accounting
	//  (vm.overcommit_memory = 2), at the cost of a system call per commit. Decommitted pages release their memory and
	//  stay accessible, as Linux keeps the commit charge of pages that were written until their span is unmapped, so
	//  the charge follows the peak use of each span rather than its current use. Ignored with disable_decommit,
	//  huge pages or a custom memory interface, and on other platforms, where mappings are already reserve-only
	//  while decommit is enabled. After initialization the config value reflects if the mode is in use.
	int reserve_only;
} rpmalloc_config_t;

//! Initialize allocator and the calling thread, as rpmalloc_initialize_config with a null configuration. Returns 0
//  once the allocator is initialized, also if it already was (the memory interface is then not applied), and -1 if
//  initialization failed. The heap of the calling thread is created here or on demand: if its memory cannot be
//  mapped, the allocations of the thread return null, each retrying to get a heap
RPMALLOC_EXPORT int
rpmalloc_initialize(const rpmalloc_interface_t* memory_interface);

//! Returned by rpmalloc_initialize_config when the allocator was already initialized, the memory interface and
//  configuration passed were not applied
#define RPMALLOC_ALREADY_INITIALIZED 1

//! Initialize allocator and the calling thread with the given memory interface and configuration. A null memory
//  interface uses the default implementation, a null configuration the current one (the defaults, or the
//  configuration in effect after an earlier initialization). The memory interface is copied and not changed, so it can
//  be const or go out of scope after the call, and changing it afterwards has no effect. If it lacks memory_map or
//  memory_unmap the default functions are used for all four memory functions. Returns 0 if the allocator was
//  initialized with them, RPMALLOC_ALREADY_INITIALIZED if it was already initialized (by an earlier call or an
//  allocation, also on another thread) and they were not applied, and -1 if initialization failed (huge pages
//  requested but not available), leaving the allocator uninitialized and enable_huge_pages cleared in the
//  configuration in effect, so the next initialization runs on normal pages. An allocation whose implicit
//  initialization fails this way returns null. The configuration in effect is copied back to config if not null.
//  Memory mapped through the global memory interface, the default one or one passed to an initialization, that a
//  finalize keeps (heap memory without unmap_on_finalize, huge blocks still allocated) is unmapped through the
//  interface of the latest initialization, so initializing again with a different interface while such memory is live
//  is not supported. The spans and huge blocks that the default functions mapped for a first class heap configured with
//  only a page name are excepted, they are unmapped through the default functions
RPMALLOC_EXPORT int
rpmalloc_initialize_config(const rpmalloc_interface_t* memory_interface, rpmalloc_config_t* config);

//! Get allocator configuration in effect
RPMALLOC_EXPORT const rpmalloc_config_t*
rpmalloc_config(void);

//! Finalize allocator and the calling thread, and unmap the cached huge block mappings. Does nothing if the allocator
//  is not initialized. The memory of the heaps, every block still allocated included (except the huge blocks a thread
//  heap or a released first class heap allocated in an earlier initialization without unmap_on_finalize, which stay
//  mapped), is unmapped only with unmap_on_finalize, after which no block may be used. Memory it keeps that was mapped
//  through the global memory interface, the default one or one passed to the initialization, is unmapped through the
//  interface of the latest initialization, except the spans and huge blocks that the default functions mapped for a
//  first class heap configured with only a page name, which are unmapped through the default functions, see
//  rpmalloc_initialize_config. The configuration in effect is kept for later initializations without a configuration,
//  the implicit initialization of an allocation, a thread initialize or a heap acquire included, so one with huge pages
//  in use requests them again
RPMALLOC_EXPORT void
rpmalloc_finalize(void);

//! Initialize allocator for calling thread. Initializes the allocator first if it is not initialized, also after
//  rpmalloc_finalize, as an allocation does, or waits for another thread initializing it
RPMALLOC_EXPORT void
rpmalloc_thread_initialize(void);

//! Finalize allocator for calling thread, releasing its heap for reuse by other threads. Done automatically at
//  thread exit, except on Windows for the thread that made the first initialization of the process, unless rpmalloc is
//  built as a DLL. It is taken as the main thread and keeps its heap at exit even if it is not the main thread of the
//  process, also after rpmalloc_finalize. Another thread initializing the allocator again after rpmalloc_finalize
//  releases its heap at exit
RPMALLOC_EXPORT void
rpmalloc_thread_finalize(void);

//! Perform deferred deallocations pending for the calling thread heap: collect the blocks other threads freed into its
//  full pages, and decommit its free pages beyond the retain count right away and the free pages thread heaps gave up
//  that none took for the share delay (PAGE_SHARE_DELAY_MS, 1s). It leaves the heap the free blocks and pages it keeps
//  for its next allocations, and is cheap enough to call often. At most once a second a call also decommits the pages
//  of threads that exited more than a second ago and whose blocks have all been freed. That takes a time that grows
//  with the blocks other threads freed since those threads exited, without holding a lock. With first class heaps,
//  while a heap from rpmalloc_heap_acquire_ex released holding blocks is retired (see rpmalloc_heap_acquire_ex), each
//  call also sweeps one retired heap, holding the global heap lock for a time that grows with the blocks other threads
//  freed into that heap since its last sweep, then decommits or unmaps memory through the interface of that heap after
//  dropping the lock. The call skips the work that needs the heap lock if another thread holds it.
//  rpmalloc_thread_collect_unused and rpmalloc_thread_trim do the same, a trim waits for it a few milliseconds at most
RPMALLOC_EXPORT void
rpmalloc_thread_collect(void);

//! Collect all of the memory the calling thread heap holds without using it: the blocks other threads freed into its
//  pages, the free blocks it keeps for its next allocations and the pages left without used blocks, including the
//  last available page of each size class, and decommit its free pages beyond the few small and medium-small pages
//  it keeps for reuse, and the shared free pages and the pages of exited threads as rpmalloc_thread_collect does. For a
//  thread about to wait for work or stop allocating for a while, its next allocations initialize pages again. Sweeps a
//  retired heap as rpmalloc_thread_collect does
RPMALLOC_EXPORT void
rpmalloc_thread_collect_unused(void);

//! Release the memory of every free page of the calling thread heap and of the cached huge block mappings, whatever the
//  decommit configuration, after collecting the blocks other threads freed and the pages left without used blocks, and
//  decommit the free pages thread heaps gave up that none took yet. With disable_decommit set the pages stay committed
//  and only their physical memory is released (default memory interface without huge pages only). The huge block cache
//  and the given up pages are shared by all threads, those of every thread are released. For a program giving memory
//  back at a moment it chooses, as between phases of work or after a temporary peak, its next allocations fault the
//  pages in again. Also releases the memory of the pages of exited threads whose blocks have all been freed,
//  however short ago they exited, and sweeps a retired heap as rpmalloc_thread_collect does. If another thread holds
//  the global heap lock it skips the sweep, and the pages of exited threads if the lock is held for more than a few
//  milliseconds
RPMALLOC_EXPORT void
rpmalloc_thread_trim(void);

//! Set the decommit policy of the free pages of the calling thread heap, RPMALLOC_DECOMMIT_DEFAULT, _OFF or
//  _IMMEDIATE, other values are ignored. Gives the thread a heap if it has none, or takes back the heap it left
//  idle. A latency sensitive thread can keep its free pages committed while other threads give theirs back. The
//  policy applies to the heap until the thread is finalized, it has no effect when decommit is disabled
RPMALLOC_EXPORT void
rpmalloc_thread_set_decommit_policy(int policy);

//! Leave the calling thread heap idle while the thread waits for work, as a worker of a thread pool does when it
//  finds no work, so rpmalloc_reap_idle_heaps called by another thread can collect the memory the heap holds without
//  using it. The thread takes the same heap back with rpmalloc_thread_idle_end once it has work, or with its first
//  allocation before that, and a free by the thread meanwhile is handled as a free by another thread. A thread
//  exiting with its heap idle releases it as usual. Does nothing for a thread without a heap or using a first class
//  heap
RPMALLOC_EXPORT void
rpmalloc_thread_idle_begin(void);

//! Take back the heap the calling thread left idle with rpmalloc_thread_idle_begin, waiting for a reap of it to
//  finish. Does nothing if the thread has no idle heap
RPMALLOC_EXPORT void
rpmalloc_thread_idle_end(void);

//! Reap the heaps left idle with rpmalloc_thread_idle_begin for at least min_idle_ms and used since their last reap,
//  each at most once per min_idle_ms: collect the memory they hold without using it, as rpmalloc_thread_collect_unused
//  does for the calling thread. Reaps up to max_heaps heaps and at most 64 per call, 64 if max_heaps is zero. Each heap
//  is held only for its own reap, a thread taking it back waits for that reap at most. Also collects the calling thread
//  heap as rpmalloc_thread_collect does, unless it is a first class heap, if used since its last reap and at most once
//  per min_idle_ms. Returns the number of idle heaps reaped, a call returning its limit may have left others to reap.
//  Every call also decommits the free pages thread heaps gave up that none took for the share delay and, as
//  rpmalloc_thread_collect does, the pages of exited threads whose blocks have all been freed, and unmaps the huge
//  block mappings cached without use for a second, which belong to no heap, so the memory of an idle program is
//  released while it keeps calling. Can be called from any thread
RPMALLOC_EXPORT size_t
rpmalloc_reap_idle_heaps(unsigned int min_idle_ms, unsigned int max_heaps);

//! Query if allocator is initialized for calling thread (the thread has a heap, also one left idle)
RPMALLOC_EXPORT int
rpmalloc_is_thread_initialized(void);

//! Get per-thread statistics, of the heap of the calling thread (all zero unless ENABLE_STATISTICS=1, or for a thread
//  without a heap or with its heap idle)
RPMALLOC_EXPORT void
rpmalloc_thread_statistics(rpmalloc_thread_statistics_t* stats);

//! Get global statistics (all zero unless ENABLE_STATISTICS=1)
RPMALLOC_EXPORT void
rpmalloc_global_statistics(rpmalloc_global_statistics_t* stats);

//! Dump all statistics in human readable format to file (should be a FILE*), does nothing unless ENABLE_STATISTICS=1.
//  With leak detection it reads the spans of every heap while holding the heap lock, so every call taking the lock
//  waits meanwhile: threads starting or exiting, first class heaps acquired, released or made the heap of a thread,
//  rpmalloc_reap_idle_heaps, a first class heap with its own memory interface or page name mapping a span or a huge
//  block, and for a few milliseconds a free of a block of an exited thread. Do not call it concurrently with
//  rpmalloc_heap_free_all, which unmaps spans the dump reads. The size class table sums the counters of the heaps in
//  use, its PeakAlloc column the peak of each heap: it can exceed the most blocks of the class live at once, as for two
//  heaps each peaking at 1000 blocks at different times it is 2000
RPMALLOC_EXPORT void
rpmalloc_dump_statistics(void* file);

//! Allocate a memory block of at least the given size
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc(size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE(1);

//! Allocate a memory block of at least the given size with the requested size zero initialized, the bytes beyond it
//  up to the usable size of the block are not
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpzalloc(size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE(1);

//! Allocate a memory block of at least num times size bytes with the requested size zero initialized, the bytes
//  beyond it up to the usable size of the block are not
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpcalloc(size_t num, size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE2(1, 2);

//! Reallocate the given block to at least the given size
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rprealloc(void* ptr, size_t size) RPMALLOC_ATTRIB_ALLOC_SIZE(2);

//! Reallocate the given block to at least the given size and alignment,
//  with optional control flags (see RPMALLOC_NO_PRESERVE and RPMALLOC_GROW_OR_FAIL).
//  oldsize is the number of bytes of the block to preserve, at most its usable size, or zero to preserve the whole
//  usable size. Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpaligned_realloc(void* ptr, size_t alignment, size_t size, size_t oldsize, unsigned int flags)
    RPMALLOC_ATTRIB_ALLOC_SIZE(3);

//! Allocate a memory block of at least the given size and alignment.
//  Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpaligned_alloc(size_t alignment, size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE(2);

//! Allocate a memory block of at least the given size and alignment with the requested size zero initialized, the
//  bytes beyond it up to the usable size of the block are not.
//  Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpaligned_zalloc(size_t alignment, size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE(2);

//! Allocate a memory block of at least num times size bytes and the given alignment with the requested size zero
//  initialized, the bytes beyond it up to the usable size of the block are not.
//  Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpaligned_calloc(size_t alignment, size_t num, size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE2(2, 3);

//! Allocate a memory block of at least the given size and alignment.
//  Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmemalign(size_t alignment, size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE(2);

//! Allocate a memory block of at least the given size and alignment, stored in memptr. Returns 0 on success, EINVAL
//  with memptr unchanged if memptr is null or the alignment is not a power of two multiple of sizeof(void*), as POSIX
//  requires, and ENOMEM with memptr set to null if the block could not be allocated, also for an alignment of
//  RPMALLOC_MAX_ALIGNMENT or more. On failure errno is set to the error returned.
RPMALLOC_EXPORT int
rpposix_memalign(void** memptr, size_t alignment, size_t size);

//! Free the given memory block
RPMALLOC_EXPORT void
rpfree(void* ptr);

//! Query the usable size of the given memory block (from given pointer to the end of block)
RPMALLOC_EXPORT size_t
rpmalloc_usable_size(void* ptr);

//! Dummy empty function for forcing linker symbol inclusion
RPMALLOC_EXPORT void
rpmalloc_linker_reference(void);

#if RPMALLOC_FIRST_CLASS_HEAPS

//! Heap type
typedef struct heap_t rpmalloc_heap_t;

//! Acquire a new heap. Will reuse a released first class heap holding no live block or a heap not used yet, or else
//  map memory for new heaps. Initializes the allocator first if it is not initialized, as rpmalloc_thread_initialize
//  does. Returns null if the memory for a new heap cannot be mapped, or if that initialization fails (huge pages
//  requested but not available, see rpmalloc_initialize_config). Heap API is implemented with the strict assumption
//  that only one single thread will call heap functions for a given heap at any given time, frees of its blocks with
//  rpfree included, no functions are thread safe.
RPMALLOC_EXPORT rpmalloc_heap_t*
rpmalloc_heap_acquire(void);

//! Configuration of a first class heap, see rpmalloc_heap_acquire_ex
typedef struct rpmalloc_heap_config_t {
	//! Memory interface mapping the spans and huge blocks of the heap, null for the global interface. The memory_map
	//  and memory_unmap functions must be set. Unless both memory_commit and memory_decommit are set, the memory is
	//  used as mapped and never decommitted. The interface must stay valid until the memory of the heap is unmapped,
	//  see rpmalloc_heap_acquire_ex
	const rpmalloc_interface_t* memory_interface;
	//! Name of the mappings of the heap for systems supporting it, null for the global page name. Applied to
	//  mappings of the default memory interface only, the string must stay valid until the heap is released
	const char* page_name;
} rpmalloc_heap_config_t;

//! Acquire a first class heap with its own memory interface and page name, so a heap can be backed by memory the
//  program provides while the other heaps use the global interface, and heaps can be told apart in the process memory
//  maps. The memory of a heap with a memory interface or page name is never handed to another heap or a thread, and its
//  huge blocks bypass the huge block cache. A released heap holding no live block, huge blocks aside, unmaps its memory
//  through its interface on release. One still holding blocks is retired: it is not reused while they are live, and
//  unless it has the RPMALLOC_DECOMMIT_OFF policy it keeps no free page committed. Its release decommits the free pages
//  it holds through its interface, and a sweep, collecting the blocks other threads freed into a retired heap under the
//  global heap lock, decommits the pages they leave free the same way after dropping the lock. Once the blocks are all
//  freed, the next sweep of the heap unmaps its memory through its interface and makes it reusable. Every heap release,
//  by rpmalloc_heap_release, rpmalloc_heap_thread_set_current, rpmalloc_thread_finalize or a thread exit, sweeps one
//  retired heap, round robin, and so does each rpmalloc_thread_collect, rpmalloc_thread_collect_unused or
//  rpmalloc_thread_trim call that gets the global heap lock on its one try. A finalize with unmap_on_finalize unmaps
//  the memory of the heaps still retired. The memory interface must stay valid until every span and huge block of the
//  heap is unmapped. An interface passed to the initialization also configures a heap, the allocator maps with a copy
//  of that one. A null config, or one without interface and page name, acquires a heap as rpmalloc_heap_acquire does.
//  Returns null if the heap cannot be created, with errno EINVAL if the memory interface lacks memory_map or
//  memory_unmap
RPMALLOC_EXPORT rpmalloc_heap_t*
rpmalloc_heap_acquire_ex(const rpmalloc_heap_config_t* config);

//! Release a heap (does NOT free the memory allocated by the heap, use rpmalloc_heap_free_all before releasing the
//  heap). Releasing a heap will enable it to be reused by other threads, a heap still holding blocks other than huge
//  blocks only as the heap of a thread, or if it has its own memory interface or page name only once its blocks are
//  freed and a sweep unmapped its memory (see rpmalloc_heap_acquire_ex). Blocks still allocated can then be freed by
//  any thread, also while another thread takes the heap. Safe to pass a null pointer.
RPMALLOC_EXPORT void
rpmalloc_heap_release(rpmalloc_heap_t* heap);

//! Allocate a memory block of at least the given size using the given heap.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_alloc(rpmalloc_heap_t* heap, size_t size) RPMALLOC_ATTRIB_MALLOC RPMALLOC_ATTRIB_ALLOC_SIZE(2);

//! Allocate a memory block of at least the given size using the given heap. The returned
//  block will have the requested alignment. Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_alloc(rpmalloc_heap_t* heap, size_t alignment, size_t size) RPMALLOC_ATTRIB_MALLOC
    RPMALLOC_ATTRIB_ALLOC_SIZE(3);

//! Allocate a memory block of at least the given size using the given heap with the requested size zero initialized,
//  the bytes beyond it up to the usable size of the block are not. The returned block will have the requested
//  alignment. Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_zalloc(rpmalloc_heap_t* heap, size_t alignment, size_t size) RPMALLOC_ATTRIB_MALLOC
    RPMALLOC_ATTRIB_ALLOC_SIZE(3);

//! Allocate a memory block of at least num times size bytes using the given heap with the requested size zero
//  initialized, the bytes beyond it up to the usable size of the block are not.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_calloc(rpmalloc_heap_t* heap, size_t num, size_t size) RPMALLOC_ATTRIB_MALLOC
    RPMALLOC_ATTRIB_ALLOC_SIZE2(2, 3);

//! Allocate a memory block of at least num times size bytes using the given heap with the requested size zero
//  initialized, the bytes beyond it up to the usable size of the block are not. The returned block will have the
//  requested alignment. Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_calloc(rpmalloc_heap_t* heap, size_t alignment, size_t num, size_t size) RPMALLOC_ATTRIB_MALLOC
    RPMALLOC_ATTRIB_ALLOC_SIZE2(3, 4);

//! Reallocate the given block to at least the given size, with optional control flags (see RPMALLOC_NO_PRESERVE and
//  RPMALLOC_GROW_OR_FAIL). The memory block MUST be allocated by the same heap given to this function.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_realloc(rpmalloc_heap_t* heap, void* ptr, size_t size, unsigned int flags) RPMALLOC_ATTRIB_ALLOC_SIZE(3);

//! Reallocate the given block to at least the given size, with optional control flags (see RPMALLOC_NO_PRESERVE and
//  RPMALLOC_GROW_OR_FAIL). The memory block MUST be allocated by the same heap given to this function. The returned
//  block will have the requested alignment. Alignment must be zero or a power of two below RPMALLOC_MAX_ALIGNMENT.
RPMALLOC_EXPORT RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_realloc(rpmalloc_heap_t* heap, void* ptr, size_t alignment, size_t size, unsigned int flags)
    RPMALLOC_ATTRIB_ALLOC_SIZE(4);

//! Free the given memory block from the given heap. The memory block MUST be allocated
//  by the same heap given to this function.
RPMALLOC_EXPORT void
rpmalloc_heap_free(rpmalloc_heap_t* heap, void* ptr);

//! Free all memory allocated by the heap, unmapping the memory of the heap. The heap can then allocate again
RPMALLOC_EXPORT void
rpmalloc_heap_free_all(rpmalloc_heap_t* heap);

//! Free all memory allocated by the heap, keeping the memory of its pages mapped and committed for its next
//  allocations, which then reuse it without mapping new memory or page faults. The huge blocks of the heap are freed
//  as by rpfree. The heap MUST be a first class heap acquired with rpmalloc_heap_acquire or rpmalloc_heap_acquire_ex,
//  not the current heap of a thread. The free pages follow the decommit policy of the heap: by default pages not
//  reused through a decommit window are decommitted as pages freed one by one are, so pages a larger working set left
//  behind do not stay committed, RPMALLOC_DECOMMIT_OFF keeps them committed and RPMALLOC_DECOMMIT_IMMEDIATE decommits
//  those beyond the few kept for reuse at the reset. Use rpmalloc_heap_free_all to unmap the memory of the heap
RPMALLOC_EXPORT void
rpmalloc_heap_reset(rpmalloc_heap_t* heap);

//! Release the memory of every free page of the heap, and what belongs to no heap: the cached huge block mappings, the
//  free pages thread heaps gave up and the pages of exited threads whose blocks have all been freed, as
//  rpmalloc_thread_trim does for the calling thread heap
RPMALLOC_EXPORT void
rpmalloc_heap_trim(rpmalloc_heap_t* heap);

//! Set the decommit policy of the free pages of the heap, as rpmalloc_thread_set_decommit_policy does for the
//  calling thread heap. The policy applies to the heap until it is released
RPMALLOC_EXPORT void
rpmalloc_heap_set_decommit_policy(rpmalloc_heap_t* heap, int policy);

//! Set the huge page mode of the huge blocks the heap allocates, RPMALLOC_HUGE_PAGES_DEFAULT, _ON or _OFF (other
//  values are ignored), applied when a huge block is mapped, so a program can have huge pages for a few large
//  buffers without changing the process configuration. A cached huge block mapping keeps its advice and is only
//  reused for a huge block of a heap with the same effective mode. Transparent huge pages only (Linux), ignored for
//  a custom memory interface. The mode applies to the heap until it is released. First class heaps only, thread
//  heaps use the process configuration
RPMALLOC_EXPORT void
rpmalloc_heap_set_huge_pages(rpmalloc_heap_t* heap, int mode);

//! Heap statistics, see rpmalloc_heap_statistics
struct rpmalloc_heap_statistics_t {
	//! Number of bytes allocated, counted by block size rather than requested size
	size_t allocated_size;
	//! Number of bytes committed
	size_t committed_size;
	//! Number of bytes mapped
	size_t mapped_size;
};

//! Get heap statistics, all zero unless RPMALLOC_HEAP_STATISTICS is non-zero. A block of a thread heap freed by
//  another thread stays counted until the owner thread takes it back, once the freeing thread has handed it over. The
//  owner takes back the blocks freed into a full page, and those of a page whose last used block another thread freed
//  (the free blocks the owner set aside from the page for its next allocations count as used), when it refills a size
//  class or calls rpmalloc_thread_collect, and any other block once it has allocated the free blocks it holds of its
//  page and allocates from the page again. rpmalloc_thread_collect_unused and rpmalloc_thread_trim take back every
//  block handed over. Blocks of a first class heap and huge blocks are uncounted when freed. The counters are updated
//  by the owner without synchronization, call this from the owner thread or while the heap is not in use
RPMALLOC_EXPORT struct rpmalloc_heap_statistics_t
rpmalloc_heap_statistics(rpmalloc_heap_t* heap);

//! Set the given heap as the current heap for the calling thread. A heap MUST only be current heap
//  for a single thread, a heap can never be shared between multiple threads. The previous
//  current heap for the calling thread is released to be reused by other threads, as
//  rpmalloc_heap_release releases a first class heap. From then on rpmalloc_heap_free_all does
//  not free the huge blocks of the heap, which any thread can free. A null heap leaves the
//  thread as one that has not allocated yet, its next allocation, rpmalloc_thread_initialize or
//  rpmalloc_thread_set_decommit_policy gives it a thread heap.
RPMALLOC_EXPORT void
rpmalloc_heap_thread_set_current(rpmalloc_heap_t* heap);

//! Returns which heap owns the given block, null for a null pointer. For comparison only: the heap can be the heap
//  of another thread, a released heap or the internal heap holding the pages of exited threads, which
//  rpmalloc_heap_release, rpmalloc_heap_free_all, rpmalloc_heap_reset and rpmalloc_heap_thread_set_current ignore
RPMALLOC_EXPORT rpmalloc_heap_t*
rpmalloc_get_heap_for_ptr(void* ptr);

#endif

#ifdef __cplusplus
}
#endif
