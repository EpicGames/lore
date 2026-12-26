/* rpmalloc.c  -  Memory allocator  -  2016-2020 Mattias Jansson
 *
 * SPDX-FileCopyrightText: 2016-2020 Mattias Jansson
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

#include "rpmalloc.h"

#include <errno.h>
#include <string.h>

#include <stdio.h>
#include <stdint.h>
#include <stdatomic.h>

#if !defined(__has_builtin)
#define __has_builtin(b) 0
#endif

#if defined(__clang__)
#pragma clang diagnostic ignored "-Wunused-macros"
#pragma clang diagnostic ignored "-Wunused-function"
#if __has_warning("-Wreserved-identifier")
#pragma clang diagnostic ignored "-Wreserved-identifier"
#endif
#if __has_warning("-Wstatic-in-inline")
#pragma clang diagnostic ignored "-Wstatic-in-inline"
#endif
#if __has_warning("-Wunsafe-buffer-usage")
#pragma clang diagnostic ignored "-Wunsafe-buffer-usage"
#endif
#if __has_warning("-Wimplicit-void-ptr-cast")
#pragma clang diagnostic ignored "-Wimplicit-void-ptr-cast"
#endif
#if __has_warning("-Wallocator-wrappers")
#pragma clang diagnostic ignored "-Wallocator-wrappers"
#endif
#elif defined(__GNUC__)
#pragma GCC diagnostic ignored "-Wunused-macros"
#pragma GCC diagnostic ignored "-Wunused-function"
#endif

#if defined(_WIN32) || defined(__WIN32__) || defined(_WIN64)
#define PLATFORM_WINDOWS 1
#define PLATFORM_POSIX 0
#else
#define PLATFORM_WINDOWS 0
#define PLATFORM_POSIX 1
#endif

#if defined(_MSC_VER)
#define NOINLINE __declspec(noinline)
#define FORCEINLINE __forceinline
#else
#define NOINLINE __attribute__((noinline))
#define FORCEINLINE inline __attribute__((always_inline))
#endif

#if PLATFORM_WINDOWS
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <fibersapi.h>
#include <intsafe.h>
static DWORD fls_key = FLS_OUT_OF_INDEXES;
//! VirtualAlloc2 (Windows 10+), resolved dynamically; null on older systems
typedef PVOID(WINAPI* virtualalloc2_fn)(HANDLE, PVOID, SIZE_T, ULONG, ULONG, MEM_EXTENDED_PARAMETER*, ULONG);
static virtualalloc2_fn os_virtualalloc2;
//! GetActiveProcessorCount (Windows 7+), resolved dynamically
typedef DWORD(WINAPI* active_processor_count_fn)(WORD);
#endif
#if PLATFORM_POSIX
#include <sys/mman.h>
#include <sys/resource.h>
#include <sched.h>
#include <unistd.h>
#include <fcntl.h>
#include <pthread.h>
static pthread_key_t pthread_key;
static int pthread_key_created;
#ifdef __FreeBSD__
#include <sys/sysctl.h>
#define MAP_HUGETLB MAP_ALIGNED_SUPER
#ifndef PROT_MAX
#define PROT_MAX(f) 0
#endif
#else
#define PROT_MAX(f) 0
#endif
#ifdef __sun
extern int
madvise(caddr_t, size_t, int);
#endif
#ifndef MAP_UNINITIALIZED
#define MAP_UNINITIALIZED 0
#endif
#endif

#if defined(__linux__) || defined(__ANDROID__)
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#if !defined(MREMAP_MAYMOVE)
// The C library declares mremap and its flags only with _GNU_SOURCE, the values are the kernel's
#define MREMAP_MAYMOVE 1
#define MREMAP_FIXED 2
extern void*
mremap(void* old_address, size_t old_size, size_t new_size, int flags, ...);
#endif
#if !defined(PR_SET_VMA)
#define PR_SET_VMA 0x53564d41
#define PR_SET_VMA_ANON_NAME 0
#endif
#endif
#if defined(__APPLE__)
#include <TargetConditionals.h>
#if !TARGET_OS_IPHONE && !TARGET_OS_SIMULATOR
#include <mach/mach_vm.h>
#include <mach/vm_statistics.h>
#endif
#include <mach-o/dyld.h>
#include <pthread.h>
#endif
#if defined(__HAIKU__) || defined(__TINYC__)
#include <pthread.h>
#endif

#include <limits.h>
#if (INTPTR_MAX > INT32_MAX)
#define ARCH_64BIT 1
#define ARCH_32BIT 0
#else
#define ARCH_64BIT 0
#define ARCH_32BIT 1
#endif

#define pointer_offset(ptr, ofs) (void*)((char*)(ptr) + (ptrdiff_t)(ofs))
#define pointer_diff(first, second) (ptrdiff_t)((const char*)(first) - (const char*)(second))

////////////
///
/// Build time configurable limits
///
//////

#ifndef ENABLE_ASSERTS
#define ENABLE_ASSERTS 0
#endif
#ifndef ENABLE_UNMAP
//! When disabled the default memory interface leaves memory mapped when asked to unmap it, the memory is never reused
#define ENABLE_UNMAP 1
#endif
#ifndef ENABLE_DECOMMIT
//! Enable committing memory on demand and decommitting unused pages
#define ENABLE_DECOMMIT 1
#endif
#ifndef ENABLE_CACHE_COLORING
//! Start the blocks of medium pages a number of cache lines past the page start, taken from a hash of the page
//  address, so the block starts of different pages spread over the cache sets (see page_set_cache_color)
#define ENABLE_CACHE_COLORING 1
#endif
#ifndef ENABLE_DYNAMIC_LINK
//! Build as a dynamic library, on Windows initializing and finalizing the allocator and threads in DllMain
#define ENABLE_DYNAMIC_LINK 0
#endif
#ifndef ENABLE_OVERRIDE
//! Enable the standard library malloc/free/new/delete overrides. rpmalloc then also backs the C runtime's own
//  allocations, such as per-thread TLS allocated by the loader, which are still live at finalize: unmap_on_finalize
//  is ignored as unmapping would pull memory from under the runtime, and ENABLE_LEAK_DETECTION defaults off
#define ENABLE_OVERRIDE 1
#endif
#ifndef ENABLE_STATISTICS
#define ENABLE_STATISTICS 0
#endif
#ifndef ENABLE_THP
//! Default of the enable_thp config option, for programs that cannot pass a configuration, as with the standard
//  library override
#define ENABLE_THP 0
#endif
#ifndef ENABLE_LEAK_DETECTION
//! Detect allocations still outstanding at rpmalloc_finalize, asserting with ENABLE_ASSERTS, and print their count in
//  rpmalloc_dump_statistics. Needs the ENABLE_STATISTICS counters and follows it by default, except under
//  ENABLE_OVERRIDE, where the C runtime's allocations still live at finalize would always be reported as leaks
#if ENABLE_OVERRIDE
#define ENABLE_LEAK_DETECTION 0
#else
#define ENABLE_LEAK_DETECTION ENABLE_STATISTICS
#endif
#endif
#if ENABLE_LEAK_DETECTION && !ENABLE_STATISTICS
#error ENABLE_LEAK_DETECTION requires ENABLE_STATISTICS
#endif

////////////
///
/// Built in size configurations
///
//////

//! Stride of the page structures packed in the span metadata
#define PAGE_HEADER_SIZE 128
//! Size of the span header, which overlays the first entries of the span slot table
#define SPAN_HEADER_SIZE 128
//! Offset of the block in a huge block span, past the span header and the block's page structure
#define HUGE_HEADER_SIZE (SPAN_HEADER_SIZE + PAGE_HEADER_SIZE)

//! Alignment of the heaps sharing a mapping, so cross-thread writes to one heap (thread_free) do not falsely share a
//  cache line with a neighbour heap owned by another thread. Sized for 128 byte lines (Apple Silicon, x86 destructive
//  interference), which covers 64 byte lines too
#define HEAP_ALIGNMENT 128

#define SMALL_GRANULARITY 16

#define SMALL_BLOCK_SIZE_LIMIT (4 * 1024)
#define MEDIUM_SMALL_BLOCK_SIZE_LIMIT (32 * 1024)
#define MEDIUM_LARGE_BLOCK_SIZE_LIMIT (256 * 1024)
#define LARGE_BLOCK_SIZE_LIMIT (2 * 1024 * 1024)
//! Larger sizes fail with ENOMEM in every build, as in glibc, before the huge block size arithmetic, whose rounding up
//  to the page and span size wraps around for a size close to SIZE_MAX
#define HUGE_BLOCK_SIZE_LIMIT ((size_t)PTRDIFF_MAX)

#define SMALL_SIZE_CLASS_COUNT 73
#define MEDIUM_SMALL_SIZE_CLASS_COUNT 12
#define MEDIUM_LARGE_SIZE_CLASS_COUNT 12
#define LARGE_SIZE_CLASS_COUNT 12
#define SIZE_CLASS_COUNT \
	(SMALL_SIZE_CLASS_COUNT + MEDIUM_SMALL_SIZE_CLASS_COUNT + MEDIUM_LARGE_SIZE_CLASS_COUNT + LARGE_SIZE_CLASS_COUNT)

#define SMALL_PAGE_SIZE_SHIFT 16
#define SMALL_PAGE_SIZE (1 << SMALL_PAGE_SIZE_SHIFT)
#define SMALL_PAGE_MASK (~((uintptr_t)SMALL_PAGE_SIZE - 1))
#define MEDIUM_SMALL_PAGE_SIZE_SHIFT 20
#define MEDIUM_SMALL_PAGE_SIZE (1 << MEDIUM_SMALL_PAGE_SIZE_SHIFT)
#define MEDIUM_SMALL_PAGE_MASK (~((uintptr_t)MEDIUM_SMALL_PAGE_SIZE - 1))
#define MEDIUM_LARGE_PAGE_SIZE_SHIFT 22
#define MEDIUM_LARGE_PAGE_SIZE (1 << MEDIUM_LARGE_PAGE_SIZE_SHIFT)
#define MEDIUM_LARGE_PAGE_MASK (~((uintptr_t)MEDIUM_LARGE_PAGE_SIZE - 1))
#define LARGE_PAGE_SIZE_SHIFT 24
#define LARGE_PAGE_SIZE (1 << LARGE_PAGE_SIZE_SHIFT)
#define LARGE_PAGE_MASK (~((uintptr_t)LARGE_PAGE_SIZE - 1))

#define SPAN_SIZE (256 * 1024 * 1024)
#define SPAN_MASK (~((uintptr_t)(SPAN_SIZE - 1)))

//! A span is divided in slots of the small page size. The slot table at the span start maps each slot to the page
//  holding it, so the page of a block is one load at an address computed from the block address alone. A page larger
//  than a slot is mapped by each of its slots
#define SPAN_SLOT_SHIFT SMALL_PAGE_SIZE_SHIFT
#define SPAN_SLOT_COUNT (SPAN_SIZE >> SPAN_SLOT_SHIFT)
//! log2 of the slot table entry size
#define SPAN_SLOT_ENTRY_SHIFT 4
#define SPAN_SLOT_TABLE_SIZE (SPAN_SLOT_COUNT << SPAN_SLOT_ENTRY_SHIFT)
//! Number of slot table entries at the start of a huge block span mapping the huge block page, enough as a huge block
//  starts at most RPMALLOC_MAX_ALIGNMENT from the span start
#define SPAN_HEAD_SLOT_COUNT 4
//! The page structures of a span of pages are packed after the slot table, indexed by page
#define SPAN_PAGE_ARRAY_OFFSET SPAN_SLOT_TABLE_SIZE
//! The slot table and page structures of a span of small pages cover its first pages, which are not used
#define SPAN_SMALL_METADATA_SIZE (SPAN_PAGE_ARRAY_OFFSET + ((SPAN_SIZE / SMALL_PAGE_SIZE) * PAGE_HEADER_SIZE))
#define SPAN_SMALL_FIRST_PAGE ((SPAN_SMALL_METADATA_SIZE + (SMALL_PAGE_SIZE - 1)) / SMALL_PAGE_SIZE)
//! Spans of larger pages keep the metadata in the first page, which is not used
#define SPAN_FIRST_PAGE 1
//! Spans committing on demand commit their metadata in chunks of this size, the slot table and the first chunk of
//  page structures when mapped
#define SPAN_METADATA_COMMIT_CHUNK (64 * 1024)
#define SPAN_METADATA_COMMIT_INITIAL (SPAN_PAGE_ARRAY_OFFSET + SPAN_METADATA_COMMIT_CHUNK)

//! Cache colors of medium pages. The blocks of a medium page start a whole number of cache color steps past the page
//  start, below PAGE_COLOR_COUNT steps, which spreads the block starts of different pages over the cache sets indexed
//  by the address bits within a memory page. Medium size classes are multiples of 1KiB, so without an offset every
//  medium block starts in one of four of the 64 sets of a typical 32KiB 8-way L1 data cache (see
//  page_set_cache_color). The step is the alignment every block keeps, which aligned allocations rely on
#define PAGE_COLOR_STEP 64
#define PAGE_COLOR_COUNT 64
//! Pages of at least this many blocks give up their last block for a color past the space left after it, at most a
//  thirty-second of the page. Pages of fewer blocks only take colors in that space
#define PAGE_COLOR_DROP_MIN_BLOCKS 32

////////////
///
/// Utility macros
///
//////

#if ENABLE_ASSERTS
#undef NDEBUG
#if defined(_MSC_VER) && !defined(_DEBUG)
#define _DEBUG
#endif
#include <assert.h>
#define RPMALLOC_TOSTRING_M(x) #x
#define RPMALLOC_TOSTRING(x) RPMALLOC_TOSTRING_M(x)
//! A failed assert calls the error callback of the global memory interface if set, with the message, the condition
//  and the source location in one string literal, else the standard assert() with the message and the condition. The
//  condition is evaluated once, and if the callback returns, execution continues past the check
#define rpmalloc_assert(truth, message)                                                           \
	do {                                                                                          \
		if (!(truth)) {                                                                           \
			if (global_memory_interface->error_callback)                                          \
				global_memory_interface->error_callback(message " (" #truth ") at " __FILE__      \
				                                                ":" RPMALLOC_TOSTRING(__LINE__)); \
			else                                                                                  \
				assert(0 && (message " (" #truth ")"));                                           \
		}                                                                                         \
	} while (0)
#else
#define rpmalloc_assert(truth, message) \
	do {                                \
	} while (0)
#endif

//! Store num * size in total, returning non-zero on overflow
static inline int
size_mul_overflow(size_t num, size_t size, size_t* total) {
#if PLATFORM_WINDOWS
	return (SizeTMult(num, size, total) != S_OK);
#else
	return __builtin_umull_overflow(num, size, total);
#endif
}

////////////
///
/// Statistics
///
//////

#if ENABLE_STATISTICS

typedef struct rpmalloc_statistics_t {
	atomic_size_t page_mapped;
	atomic_size_t page_mapped_peak;
	atomic_size_t page_commit;
	atomic_size_t page_decommit;
	atomic_size_t page_active;
	atomic_size_t page_active_peak;
	atomic_size_t huge_alloc;
	atomic_size_t huge_alloc_peak;
	atomic_size_t heap_count;
} rpmalloc_statistics_t;

static rpmalloc_statistics_t global_statistics;

//! Subtract, clamping at zero. Page counters count pages of the configured page size, which an initialize can change
//  while heaps kept by a finalize hold memory mapped before, whose decommit or unmap then subtracts a different count
static void
statistics_sub_saturating(atomic_size_t* counter, size_t value) {
	size_t current = atomic_load_explicit(counter, memory_order_relaxed);
	size_t next;
	do {
		next = (current > value) ? (current - value) : 0;
	} while (
	    !atomic_compare_exchange_weak_explicit(counter, &current, next, memory_order_relaxed, memory_order_relaxed));
}

//! Per size class block counters. Not atomic: written by the heap's owner (counting cross-thread frees when it
//  collects them) or, once the heap is released, under the heap lock or by the orphan pass that has the heap; the
//  orphan heap's under the orphan lock
typedef struct heap_size_use_t {
	int32_t alloc_current;
	int32_t alloc_peak;
	int32_t alloc_total;
	int32_t free_total;
} heap_size_use_t;

#define _rpmalloc_stat_inc_alloc(heap, class_idx)              \
	do {                                                       \
		heap_size_use_t* _su = (heap)->size_use + (class_idx); \
		if (++_su->alloc_current > _su->alloc_peak)            \
			_su->alloc_peak = _su->alloc_current;              \
		++_su->alloc_total;                                    \
	} while (0)
#define _rpmalloc_stat_add_free(heap, class_idx, count)        \
	do {                                                       \
		heap_size_use_t* _su = (heap)->size_use + (class_idx); \
		_su->alloc_current -= (int32_t)(count);                \
		_su->free_total += (int32_t)(count);                   \
	} while (0)
#define _rpmalloc_stat_inc_span_map(heap, page_type) \
	do {                                             \
		++(heap)->span_map_calls[page_type];         \
	} while (0)
//! Move the used blocks of a page changing heaps into (or, with a negative count, out of) the counters of a heap, so
//  each heap counts the blocks live in its pages and the heap taking a page counts their frees
#define _rpmalloc_stat_add_used(heap, class_idx, count)        \
	do {                                                       \
		heap_size_use_t* _su = (heap)->size_use + (class_idx); \
		_su->alloc_current += (int32_t)(count);                \
		if (_su->alloc_current > _su->alloc_peak)              \
			_su->alloc_peak = _su->alloc_current;              \
	} while (0)

#else

#define _rpmalloc_stat_inc_alloc(heap, class_idx) \
	do {                                          \
	} while (0)
#define _rpmalloc_stat_add_free(heap, class_idx, count) \
	do {                                                \
	} while (0)
#define _rpmalloc_stat_inc_span_map(heap, page_type) \
	do {                                             \
	} while (0)
#define _rpmalloc_stat_add_used(heap, class_idx, count) \
	do {                                                \
	} while (0)

#endif

#if RPMALLOC_HEAP_STATISTICS
//! First class heap statistics. The page counters are not atomic, written as the size class counters are. Huge
//  blocks are freed and reallocated by any thread, so their counters are atomic, cheap next to the cache lock or
//  system calls of those paths. Readers sum both, and as the counters are unsigned and wrap, a huge counter below
//  zero sums right
typedef struct heap_statistics_t {
	size_t allocated_size;
	size_t committed_size;
	size_t mapped_size;
	atomic_size_t huge_allocated_size;
	atomic_size_t huge_committed_size;
	atomic_size_t huge_mapped_size;
} heap_statistics_t;

//! A negative count counts freed blocks
#define _rpmalloc_heap_stat_blocks(heap, block_size, count) \
	((heap)->stats.allocated_size += (size_t)((ptrdiff_t)(count) * (ptrdiff_t)(block_size)))
#define _rpmalloc_heap_stat_add(heap, counter, size) ((heap)->stats.counter += (size_t)(size))
#define _rpmalloc_heap_stat_sub(heap, counter, size) ((heap)->stats.counter -= (size_t)(size))
#define _rpmalloc_heap_stat_huge_add(heap, counter, size) \
	atomic_fetch_add_explicit(&(heap)->stats.huge_##counter, (size_t)(size), memory_order_relaxed)
#define _rpmalloc_heap_stat_huge_sub(heap, counter, size) \
	atomic_fetch_sub_explicit(&(heap)->stats.huge_##counter, (size_t)(size), memory_order_relaxed)
//! Skip a huge block detached from the statistics of its heap when the heap was released
#define _rpmalloc_span_stat_huge_add(span, counter, size)              \
	do {                                                               \
		if (!span_get_huge_page(span)->huge_stats_detached)            \
			_rpmalloc_heap_stat_huge_add((span)->heap, counter, size); \
	} while (0)
#define _rpmalloc_span_stat_huge_sub(span, counter, size)              \
	do {                                                               \
		if (!span_get_huge_page(span)->huge_stats_detached)            \
			_rpmalloc_heap_stat_huge_sub((span)->heap, counter, size); \
	} while (0)
#else
#define _rpmalloc_heap_stat_blocks(heap, block_size, count) \
	do {                                                    \
	} while (0)
#define _rpmalloc_heap_stat_add(heap, counter, size) \
	do {                                             \
	} while (0)
#define _rpmalloc_heap_stat_sub(heap, counter, size) \
	do {                                             \
	} while (0)
#define _rpmalloc_heap_stat_huge_add(heap, counter, size) \
	do {                                                  \
	} while (0)
#define _rpmalloc_heap_stat_huge_sub(heap, counter, size) \
	do {                                                  \
	} while (0)
#define _rpmalloc_span_stat_huge_add(span, counter, size) \
	do {                                                  \
	} while (0)
#define _rpmalloc_span_stat_huge_sub(span, counter, size) \
	do {                                                  \
	} while (0)
#endif

////////////
///
/// Low level abstractions
///
//////

//! Index of the most significant bit set in a value other than zero. (N-1) ^ clz equals (N-1) - clz for clz below N,
//  and compilers fold the xor into a bit scan (bsr) instead of a clz conversion and a subtract. MSVC takes the bit
//  scan, not __lzcnt64: processors without LZCNT, such as Intel before Haswell, run that instruction as a bit scan,
//  which gives the index and not the count of zeros above it
static inline uint32_t
most_significant_bit_index(uintptr_t x) {
#if defined(_MSC_VER) && !defined(__clang__)
	unsigned long index;
#if ARCH_64BIT
	_BitScanReverse64(&index, x);
#else
	_BitScanReverse(&index, (unsigned long)x);
#endif
	return (uint32_t)index;
#elif ARCH_64BIT
	return (uint32_t)(63 ^ __builtin_clzll(x));
#else
	return (uint32_t)(31 ^ __builtin_clzl(x));
#endif
}

//! Yield to the scheduler so another runnable thread, such as a preempted lock holder, can run, which the CPU pause
//  hint of wait_spin does not do
static inline void
thread_yield(void) {
#if PLATFORM_WINDOWS
	SwitchToThread();
#else
	sched_yield();
#endif
}

#ifndef RPMALLOC_TEST_YIELD_POINTS
#define RPMALLOC_TEST_YIELD_POINTS 0
#endif
#if RPMALLOC_TEST_YIELD_POINTS
//! Test builds yield at every RPMALLOC_TEST_YIELD_POINTS-th pass of a point where another thread can interleave, so
//  races with a window of a few instructions happen often
static atomic_uint test_yield_counter;
#define test_yield_point()                                                                                           \
	do {                                                                                                             \
		if (!(atomic_fetch_add_explicit(&test_yield_counter, 1, memory_order_relaxed) % RPMALLOC_TEST_YIELD_POINTS)) \
			thread_yield();                                                                                          \
	} while (0)
#else
#define test_yield_point() \
	do {                   \
	} while (0)
#endif

#ifndef WAIT_SPIN_YIELD_THRESHOLD
//! Spin count from which wait_spin yields to the scheduler instead of pausing the CPU
#define WAIT_SPIN_YIELD_THRESHOLD 100
#endif

//! The PowerPC pause hint may never have been compiled
static inline void
wait_spin(uint32_t* spin_count) {
	if (++(*spin_count) >= WAIT_SPIN_YIELD_THRESHOLD) {
		thread_yield();
		return;
	}
#if defined(_MSC_VER)
#if defined(_M_ARM64) || defined(_M_ARM)
	__yield();
#else
	_mm_pause();
#endif
#elif (defined(__x86_64__) || defined(__i386__)) && !defined(_M_ARM64EC)
	__asm__ volatile("pause" ::: "memory");
#elif defined(__aarch64__) || (defined(__arm__) && __ARM_ARCH >= 7) || defined(_M_ARM64EC)
	__asm__ volatile("yield" ::: "memory");
#elif defined(__powerpc__) || defined(__powerpc64__)
	__asm__ volatile("or 27,27,27");
#elif defined(__sparc__)
	__asm__ volatile("rd %ccr, %g0 \n\trd %ccr, %g0 \n\trd %ccr, %g0");
#else
	struct timespec ts = {0};
	nanosleep(&ts, 0);
#endif
}

//! Prefetch a block for writing, the block at the head of a free list: the next allocation from the list reads its link
//  and the caller writes the block. A prefetch of a null or unmapped address does not fault
#if defined(__GNUC__) || defined(__clang__)
#define block_prefetch(block) __builtin_prefetch((block), 1, 3)
#elif defined(_MSC_VER)
#define block_prefetch(block) PreFetchCacheLine(PF_TEMPORAL_LEVEL_1, (block))
#else
#define block_prefetch(block) ((void)sizeof(block))
#endif

#if RPMALLOC_TEST_YIELD_POINTS
#if !PLATFORM_WINDOWS
#include <time.h>
#endif
//! Delay (ms) of the next push of a queued page to its heap's pending list, set by the tests to hold a thread between
//  queuing the page and pushing it while the owner works on the page
atomic_uint rpmalloc_test_pending_push_delay_ms;
static atomic_uint test_pending_push_count;

//! Delay (ms) of the next push of blocks freed into a full page before it reads the page's heap, set by the tests to
//  hold a thread that found the page full while other threads orphan the page and take it
atomic_uint rpmalloc_test_full_free_delay_ms;

//! Delay (ms) of the next push of blocks freed into a full page of an orphaned heap after it read the page's heap and
//  before it takes the heap lock to orphan the page, set by the tests to hold a thread while other threads orphan the
//  page, take it and fill it again
atomic_uint rpmalloc_test_orphan_full_delay_ms;

static void
test_sleep_us(unsigned int delay_us) {
#if PLATFORM_WINDOWS
	Sleep((delay_us + 999) / 1000);
#else
	struct timespec ts = {(time_t)(delay_us / 1000000), (long)(delay_us % 1000000) * 1000};
	nanosleep(&ts, 0);
#endif
}

//! Hold the thread pushing a queued page for the delay the tests set, or 100us on every eighth push
static void
test_pending_push_delay(void) {
	unsigned int delay_us =
	    atomic_exchange_explicit(&rpmalloc_test_pending_push_delay_ms, 0, memory_order_relaxed) * 1000;
	if (!delay_us && !(atomic_fetch_add_explicit(&test_pending_push_count, 1, memory_order_relaxed) & 7))
		delay_us = 100;
	if (delay_us)
		test_sleep_us(delay_us);
}

//! Hold the calling thread once for the delay the tests set, or pass a yield point
static void
test_delay_point(atomic_uint* delay) {
	unsigned int delay_ms = 0;
	if (atomic_load_explicit(delay, memory_order_relaxed))
		delay_ms = atomic_exchange_explicit(delay, 0, memory_order_relaxed);
	if (delay_ms)
		test_sleep_us(delay_ms * 1000);
	else
		test_yield_point();
}
#define test_full_free_delay() test_delay_point(&rpmalloc_test_full_free_delay_ms)
#define test_orphan_full_delay() test_delay_point(&rpmalloc_test_orphan_full_delay_ms)

//! Delay (ms) of the next unmap of mappings taken out of the huge block cache, set by the tests
atomic_uint rpmalloc_test_huge_unmap_delay_ms;
#define test_huge_unmap_delay() test_delay_point(&rpmalloc_test_huge_unmap_delay_ms)

//! Limit of the memory committed and not decommitted, as the commit limit of Windows, set by the tests of statistics
//  builds. A commit that would exceed it fails
atomic_size_t rpmalloc_test_commit_limit;
#else
#define test_huge_unmap_delay() \
	do {                        \
	} while (0)
#define test_pending_push_delay() \
	do {                          \
	} while (0)
#define test_full_free_delay() \
	do {                       \
	} while (0)
#define test_orphan_full_delay() \
	do {                         \
	} while (0)
#endif

//! Most milliseconds a free waits for the heap lock, in steps of the clock, which are longer on some systems
#define HEAP_LOCK_WAIT_MS 2

#if RPMALLOC_TEST_YIELD_POINTS
//! Milliseconds a free waits for the heap lock, see heap_lock_acquire_bounded, raised by the tests holding the lock
atomic_uint rpmalloc_test_heap_lock_wait_ms = HEAP_LOCK_WAIT_MS;
#define heap_lock_wait_ms() atomic_load_explicit(&rpmalloc_test_heap_lock_wait_ms, memory_order_relaxed)
//! Set to 1 by the tests to hold the next push of blocks freed into a full page to the list of the page's heap, after
//  the heap was found not orphaned, see test_hold_point
atomic_uint rpmalloc_test_full_push_hold;
//! Set to 1 by the tests to hold the next push of blocks freed into a full page that stays with an orphaned heap
atomic_uint rpmalloc_test_full_kept_hold;
//! Set to 1 by the tests to hold the next orphan pass while it hands the pages of a released heap to the orphan lists,
//  see test_hold_point
atomic_uint rpmalloc_test_orphan_pass_hold;
//! Set to 1 by the tests to hold the next orphan pass after it handed over the pages, before it flags the heaps
//  orphaned
atomic_uint rpmalloc_test_orphan_flag_hold;
//! Set to 1 by the tests to hold the next heap release with the heap lock held, see test_hold_point
atomic_uint rpmalloc_test_heap_lock_hold;
//! Set by the tests for every free to give up on the heap lock at once
atomic_uint rpmalloc_test_heap_lock_busy;
//! Frees that gave up on the heap lock, and the ones of them that waited as long as a free waits
atomic_uint rpmalloc_test_heap_lock_given_up;
atomic_uint rpmalloc_test_heap_lock_waited_out;
#if RPMALLOC_FIRST_CLASS_HEAPS
//! Set to 1 by the tests to hold the next sweep of a retired heap with the heap lock held, see test_hold_point
atomic_uint rpmalloc_test_sweep_hold;
#endif

//! Hold the calling thread if the tests set the hold to 1: sets it to 2 and waits until the tests clear it, at most 10
//  seconds before clearing it itself
static void
test_hold_point(atomic_uint* hold) {
	unsigned int expected = 1;
	if (!atomic_compare_exchange_strong_explicit(hold, &expected, 2, memory_order_relaxed, memory_order_relaxed))
		return;
	for (unsigned int iwait = 0; iwait < 10000; ++iwait) {
		if (!atomic_load_explicit(hold, memory_order_relaxed))
			return;
		test_sleep_us(1000);
	}
	atomic_store_explicit(hold, 0, memory_order_relaxed);
}
#define test_full_push_hold(was_orphaned)                   \
	do {                                                    \
		if (!(was_orphaned))                                \
			test_hold_point(&rpmalloc_test_full_push_hold); \
	} while (0)
//! Most blocks one free freed again as the heap it pushed its block to was orphaned meanwhile
atomic_uint rpmalloc_test_free_flushed;
#define test_free_flushed(count)                                                                      \
	do {                                                                                              \
		if ((count) > atomic_load_explicit(&rpmalloc_test_free_flushed, memory_order_relaxed))        \
			atomic_store_explicit(&rpmalloc_test_free_flushed, (count), memory_order_relaxed);        \
	} while (0)
#define test_full_kept_hold(orphaned)                       \
	do {                                                    \
		if ((orphaned) == PAGE_ORPHAN_FULL_KEPT)            \
			test_hold_point(&rpmalloc_test_full_kept_hold); \
	} while (0)
#define test_orphan_pass_hold() test_hold_point(&rpmalloc_test_orphan_pass_hold)
#define test_orphan_flag_hold() test_hold_point(&rpmalloc_test_orphan_flag_hold)
#define test_heap_lock_hold() test_hold_point(&rpmalloc_test_heap_lock_hold)
#define test_heap_lock_busy() (atomic_load_explicit(&rpmalloc_test_heap_lock_busy, memory_order_relaxed) != 0)
#define test_heap_lock_count(counter) atomic_fetch_add_explicit(&counter, 1, memory_order_relaxed)
#define test_sweep_hold() test_hold_point(&rpmalloc_test_sweep_hold)
#else
#define heap_lock_wait_ms() HEAP_LOCK_WAIT_MS
#define test_full_push_hold(was_orphaned) \
	do {                                  \
	} while (0)
#define test_full_kept_hold(orphaned) \
	do {                              \
	} while (0)
#define test_free_flushed(count) \
	do {                         \
	} while (0)
#define test_orphan_pass_hold() \
	do {                        \
	} while (0)
#define test_orphan_flag_hold() \
	do {                        \
	} while (0)
#define test_heap_lock_hold() \
	do {                      \
	} while (0)
#define test_heap_lock_busy() 0
#define test_heap_lock_count(counter) \
	do {                              \
	} while (0)
#define test_sweep_hold() \
	do {                  \
	} while (0)
#endif

#if defined(__GNUC__) || defined(__clang__)

//! The condition is made 0 or 1 first, __builtin_expect takes a long, which drops the upper 32 bits of a 64-bit flag
//  test where long is 32 bits (Windows, 32-bit targets)
#define EXPECTED(x) __builtin_expect(!!(x), 1)
#define UNEXPECTED(x) __builtin_expect(!!(x), 0)
//! Keep the machine outliner of clang on ARM64 from moving instructions the entry points have in common into functions
//  they then call. Apple clang runs it on functions optimized for size, which it does to any function it takes for
//  cold: the free and delete functions were, see rpfree, and a small block malloc and free pair took nearly twice the
//  cycles. Compilers without the attribute for it leave functions with an explicit section alone, here the section they
//  are in anyway
#if defined(__has_attribute)
#if __has_attribute(nooutline)
#define NO_OUTLINE __attribute__((nooutline))
#endif
#endif
#if !defined(NO_OUTLINE)
#if defined(__APPLE__) && defined(__aarch64__)
#define NO_OUTLINE __attribute__((section("__TEXT,__text,regular,pure_instructions")))
#else
#define NO_OUTLINE
#endif
#endif
//! Cache line alignment of the entry points and the out of line allocation slow path and cross-thread free functions.
//  Moved across fetch block boundaries by unrelated code changes, they swung the speed of tight allocation loops by up
//  to 12% and of cross-thread frees by 15%. The static functions are not kept from the outliner: ThinLTO cannot inline
//  a function into other files if it calls a static function with an explicit section
#define CODE_ALIGNED __attribute__((aligned(64)))
#define ENTRY_ALIGNED CODE_ALIGNED NO_OUTLINE

#else

#define EXPECTED(x) x
#define UNEXPECTED(x) x
#define CODE_ALIGNED
#define ENTRY_ALIGNED

#endif

#if defined(__GNUC__) || defined(__clang__)
#ifdef __has_builtin
#if __has_builtin(__builtin_memcpy_inline)
#define memcpy_const(x, y, s) __builtin_memcpy_inline(x, y, s)
#else
#define memcpy_const(x, y, s)                                                                                   \
	do {                                                                                                        \
		_Static_assert(__builtin_choose_expr(__builtin_constant_p(s), 1, 0), "len must be a constant integer"); \
		memcpy(x, y, s);                                                                                        \
	} while (0)
#endif

#if __has_builtin(__builtin_memset_inline)
#define memset_const(x, y, s) __builtin_memset_inline(x, y, s)
#else
#define memset_const(x, y, s)                                                                                   \
	do {                                                                                                        \
		_Static_assert(__builtin_choose_expr(__builtin_constant_p(s), 1, 0), "len must be a constant integer"); \
		memset(x, y, s);                                                                                        \
	} while (0)
#endif
#endif
#endif

#ifndef memcpy_const
#define memcpy_const(x, y, s) memcpy(x, y, s)
#define memset_const(x, y, s) memset(x, y, s)
#endif

////////////
///
/// Data types
///
//////

typedef struct heap_t heap_t;
typedef struct span_t span_t;
typedef struct page_t page_t;
typedef struct block_t block_t;
typedef struct size_class_t size_class_t;

//! Memory page type
typedef enum page_type_t {
	PAGE_SMALL,         // 64KiB
	PAGE_MEDIUM_SMALL,  // 1MiB
	PAGE_MEDIUM_LARGE,  // 4MiB
	PAGE_LARGE,         // 16MiB
	PAGE_HUGE
} page_type_t;

//! Block size class
struct size_class_t {
	uint32_t block_size;
	//! Blocks per page
	uint32_t block_count;
};

//! A memory block, linked through its first word while free
struct block_t {
	block_t* next;
};

//! A page holds blocks of one size class. The page structures are packed in the span metadata, not stored in the
//  pages, so the structures of different pages do not map to the same cache sets and blocks start at the page start,
//  or for a medium page a cache color offset past it (see page_set_cache_color).
//  The first cache line holds the fields the owner writes on every local free and refill, the second the fields
//  cross-thread frees read and the thread free list they write, so neither takes the line from the other on a free
struct page_t {
	union {
		struct {
			//! Initialized blocks not in the page local free list. Blocks in the heap free list, or freed by other
			//  threads until collected, count as used
			uint32_t block_used;
			//! Blocks initialized so far, in address order from the page start
			uint32_t block_initialized;
			block_t* local_free;
			page_t* next;
			page_t* prev;
			uint32_t block_count;
			//! Bytes committed from the page start. A page of a span committing on demand commits in parts as its
			//  blocks are initialized, other pages are committed whole
			uint32_t commit_size;
			//! Set when the page ran out of free blocks and left the available list, full pages are in no heap list.
			//  Always set on a huge block page
			uint32_t is_full : 1;
			//! Set while the page is free, in the free pages of a heap or the empty orphan pages
			uint32_t is_free : 1;
			//! Set if the memory of the uninitialized blocks is known to be zero
			uint32_t is_zero : 1;
			//! Set if the page memory was decommitted, until the page is reused
			uint32_t is_decommitted : 1;
#if defined(MADV_FREE_REUSE)
			//! Set if the memory was released with MADV_FREE_REUSABLE and stayed committed, it must be marked with
			//  MADV_FREE_REUSE before the page is used again (Apple)
			uint32_t is_purged : 1;
#endif
			//! Set when a refill took blocks the owner freed from the page local free list
			uint32_t local_reuse : 1;
			//! Set when the page received blocks freed by other threads. A page that runs out of blocks with
			//  local_reuse and without remote_fed may be rotated in the available list rather than marked full
			uint32_t remote_fed : 1;
			//! Set while the huge block span is in the span_huge list of its heap
			uint32_t is_tracked : 1;
			//! Set when the heap was released while the huge block lived, its statistics no longer count the block.
			//  Heap statistics builds only
			uint32_t huge_stats_detached : 1;
			//! Set if the memory interface that decommitted the page memory may keep its content
			uint32_t decommit_keeps : 1;
			//! Set while the huge block span is in the global huge span list, see span_huge_global_add
			uint32_t is_global_tracked : 1;
			//! Set while the committed size of the page is counted in global_page_memory, from the first commit of the
			//  page by a thread heap until it is decommitted
			uint32_t commit_counted : 1;
			//! Set when the page gave up its memory for the growth of another page, until it is decommitted for another
			//  reason or is shared as a free page, see page_commit_extend
			uint32_t gave_up_memory : 1;
			//! Most memory blocks were initialized in, for a page mapped committed, before the page took its size class
			uint32_t touched_size;
			//! Length the heap free list of the size class was found not to have, and its head then, while the page was
			//  checked for having no block in use, see heap_available_page_unused
			uint32_t in_use_count;
			block_t* in_use_head;
		};
		char owner_line[64];
	};
	//! Blocks freed by other threads: the head offset from block_start in the low 32 bits, the count in the next 30,
	//  then the THREAD_FREE_QUEUED and THREAD_FREE_FULL flags
	atomic_ullong thread_free;
	//! First block of the page, at the page memory start or a cache color offset past it, next to the thread free list
	//  coded as offsets from it. The page memory start is block_start rounded down to PAGE_COLOR_STEP *
	//  PAGE_COLOR_COUNT (see page_memory_start)
	block_t* block_start;
	heap_t* heap;
	uint32_t block_size;
	uint16_t size_class;
	//! Kept out of the flag word so reading it never waits on the byte stores of flag updates
	uint16_t page_type;
	//! Copy of the span flag, set if the pages commit on demand and may be decommitted. Captured at map time so it
	//  survives a config change across a finalize/initialize
	uint32_t commit_on_demand : 1;
	//! log2 of the commit granularity, the page size at the span's map time
	uint32_t commit_shift : 6;
	//! Set if the heap was first class when the page was initialized for its size class, cross-thread frees into the
	//  page are then not chained. Kept in the flag word the free path reads, not read from a heap line the owner
	//  writes. Pages initialized while the heap flag was clear never belong to a first class heap, so a stale page
	//  flag only stops chaining
	uint32_t heap_first_class : 1;
	//! Orphan list holding the page, PAGE_ORPHAN_LIST_PARTIAL or PAGE_ORPHAN_LIST_EMPTY, or zero. Read and written
	//  only under the orphan lock, the orphan lists link their pages both ways through next and prev
	uint8_t orphan_list;
	//! Set once the page handed out a block realigned past its start for an aligned allocation (see
	//  heap_allocate_block_aligned_colored), until the page takes a size class again. Frees into the page then take
	//  the generic free path, which finds the block start, and the page fast free key stays PAGE_KEY_GENERIC. Set by
	//  the owner while other threads free into the page, so atomic, relaxed as a realigned block reaches another
	//  thread only after the allocation that set it
	atomic_uchar has_realigned;
	//! Next page in the pending page list of the heap, written by the thread queueing the page
	page_t* pending_next;
};

//! Page is in the orphan list of its size class
#define PAGE_ORPHAN_LIST_PARTIAL 1
//! Page is in the empty orphan list of its page type
#define PAGE_ORPHAN_LIST_EMPTY 2

//! An entry of the span slot table
typedef struct page_slot_t {
	//! Page holding the slot. First in the entry, as it feeds the free list updates of a free while the key only
	//  feeds a predicted branch, so its load gets the cheaper address computation
	page_t* page;
	//! Fast free key: the owning heap with the low bit set while the page takes the fast free path (not full, huge
	//  or orphaned), zero otherwise. Heaps are aligned, so the key of another heap or the low bit alone of a thread
	//  without a heap never matches, and the fast path checks ownership and eligibility with one compare. Threads
	//  freeing into the page read it while the owner updates it, and never find their own heap in it
	atomic_uintptr_t key;
} page_slot_t;

//! Fast free key of a page that takes the generic free path
#define PAGE_KEY_GENERIC ((uintptr_t)0)

//! Owner thread ID of the orphan heap, which no thread owns. Non-zero, as a zero owner marks a first class heap
//  without a thread, which the free path treats as owned by the caller
#define ORPHAN_HEAP_OWNER ((uintptr_t)1)
//! Owner thread ID of a released first class heap until a thread or a first class request takes it. Non-zero, so the
//  blocks it still holds are freed through the cross-thread path, from any thread and while a thread takes the heap
#define RELEASED_HEAP_OWNER ((uintptr_t)1)

//! A span holds pages of one type, or a single huge block. It starts with the slot table and the page structures. A
//  span committing on demand commits the slot table when mapped and the page structures as its pages are initialized.
//  The span header overlays the first slot table entries: in a span of pages they map slots holding metadata, which
//  are never looked up, and in a huge block span, which holds the header, the page structure of the block and the
//  block, they map the huge block page
struct span_t {
	//! Slot table entries overlaid by the span header, only set in a huge block span
	page_slot_t slot_head[SPAN_HEAD_SLOT_COUNT];
	heap_t* heap;
	//! Size of the mapped region, which starts offset bytes before the span
	uint64_t mapped_size;
	span_t* next;
	//! Pages initialized, including the pages holding metadata
	uint32_t page_initialized;
	//! Pages in the span. For a huge block span the committed pages, including the slack kept from a reused mapping
	uint32_t page_count;
	//! Bytes per page, for a huge block span the configured page size at map time
	uint32_t page_size;
	page_type_t page_type;
	//! Bytes from the start of the mapped region to the span
	uint32_t offset;
	//! Pages covering the requested size of a huge block, which bound its usable size
	uint32_t page_request;
	//! Bytes of metadata committed, for spans committing on demand
	uint32_t metadata_commit;
	//! Set if the span commits its pages on demand and may decommit them. A huge block span never takes the per page
	//  commit path, the flag tells whether its tail can be committed and decommitted, by the huge block cache and by
	//  resizing in place
	uint32_t commit_on_demand : 1;
	//! log2 of the commit granularity, the page size at map time
	uint32_t commit_shift : 6;
	//! Set if a huge block mapping is sized and advised for transparent huge pages
	uint32_t huge_thp : 1;
	//! Set if a huge block mapping is advised against transparent huge pages by the huge page mode of its heap
	uint32_t huge_nohuge : 1;
	//! Set if the span is mapped for a heap with its own memory interface or page name
	uint32_t configured : 1;
	//! Set if a huge block mapping is reserve-only, its committed and reserved parts are separate mappings
	uint32_t reserved : 1;
	//! Memory interface the span is mapped with, only read if configured, see span_memory_interface
	const rpmalloc_interface_t* memory_interface;
};

//! States of a heap in the queue of released heaps, see the orphaned member of heap_t. No thread adopts a heap while a
//  pass is on it, and only the thread of the pass touches it
#define HEAP_ORPHANED 1
#define HEAP_ORPHANING 2

//! Control structure of a thread heap or a first class heap. The first HEAP_ALIGNMENT bytes hold the fields other
//  threads access, kept apart from the owner's hot allocation state so remote frees do not invalidate the owner's
//  local free lists and owner writes do not pull away the line of the remote CAS. The first cache line holds what a
//  cross-thread free reads and writes, and the heap block mapping fields, which never change. The second, from next,
//  holds the fields the owner writes when its thread goes idle or wakes, the ones reaping threads write and the
//  queue links written under the heap lock, so the heap fits in 2KiB
struct heap_t {
	union {
		struct {
			//! Owning thread ID, zero for a first class heap that is not the heap of a thread, RELEASED_HEAP_OWNER
			//  for a released first class heap
			uintptr_t owner_thread;
			//! Blocks other threads freed into full pages, per page type
			atomic_uintptr_t thread_free[4];
			//! Pages other threads freed every used block of, linked through pending_next
			atomic_uintptr_t page_pending;
			//! HEAP_ORPHANED while the heap is in the queue of released heaps with its pages handed to the orphan
			//  lists, HEAP_ORPHANING while an orphan pass hands them over, else zero. Written under the heap lock, but
			//  for the pass that ends. Read by the threads freeing into its full pages, before and after they push to
			//  its thread free lists, so it is on the line of the lists
			atomic_uint orphaned;
			//! Mapping of the heap block, set only in the first heap carved from it, which unmaps it at finalize
			uint32_t offset;
			size_t mapped_size;
			//! Links of the heap list holding the heap, written under the heap lock
			heap_t* next;
			heap_t* prev;
			union {
				//! Time (monotonic ms) the heap was released, while in the queue of released heaps
				uint64_t release_ms;
				//! Used blocks of a retired configured heap other threads have not freed yet, see heap_retired_sweep
				size_t retired_used;
			};
			//! Time (monotonic ms) the thread of the heap first began waiting for work since the heap was last used,
			//  a thread woken without work to do keeps it
			uint64_t idle_ms;
			//! Time (monotonic ms) of the last reap of the heap, or of the last check finding nothing to reap
			uint64_t reap_ms;
			//! HEAP_STATE_ACTIVE while the thread of the heap uses it, HEAP_STATE_IDLE while the thread waits for
			//  work, and HEAP_STATE_REAPING while another thread reaps it
			atomic_uint idle_state;
			//! Activity count at the last reap of the heap
			uint32_t reaped_activity;
			//! Activity count when idle_ms was taken
			uint32_t idle_activity;
			//! Set when the heap was released without being trimmed, the thread adopting it trims it first
			uint16_t release_trim;
			//! Set while the orphan pass hands the pages of the released heap to the orphan lists, or a sweep collects
			//  a retired configured heap under the heap lock, or a collect call collects the heap. The pages they free
			//  are then neither decommitted nor shared, the caller deals with all of them after
			uint16_t orphaning;
			//! Size classes of the medium-large and of the large page type, a bit each counted from the first of the
			//  type, that took the unused page of another class of late, see heap_retire_unused_page. Kept here for the
			//  space, written rarely
			uint16_t unused_class_taker[2];
#if ENABLE_ASSERTS && RPMALLOC_FIRST_CLASS_HEAPS
			//! Mark of the thread using the first class heap in a heap function or a free into its pages, zero if
			//  none, see heap_use_enter
			atomic_uint debug_user;
#endif
		};
		char remote_line[HEAP_ALIGNMENT];
	};
	//! Free blocks of each size class, taken from a page local free list
	block_t* local_free[SIZE_CLASS_COUNT];
	//! Non-full pages of each size class, the head prev pointer is the tail
	page_t* page_available[SIZE_CLASS_COUNT];
	//! Free pages of each page type, committed ones first and decommitted ones appended at page_free_tail
	page_t* page_free[4];
	page_t* page_free_tail[4];
	//! Committed free pages of each page type
	uint32_t page_free_commit_count[4];
	//! Start of the decommit window of each page type, the low 32 bits of the monotonic ms, zero while no window
	//  runs. Only compared as a difference to the current time
	uint32_t page_free_overflow_ms[4];
	//! Lowest committed free page count of each page type since its decommit window started
	uint32_t page_free_low[4];
	//! Last decommit epoch the heap freed pages in, counted in the heaps active in that epoch
	uint32_t page_free_epoch;
	//! Size decommitted from free pages of other page types beyond what committed pages needed, in small page units,
	//  used by the next commits before decommitting more. Below the units of a large page
	uint16_t page_commit_credit;
	//! Set for a first class heap, with HEAP_CONFIGURED for one with its own memory interface or page name. Set by the
	//  first class acquire on a never used heap or a released first class heap holding no live block, cleared when a
	//  released heap is handed out again. Copied to the pages initialized for a size class, whose blocks other threads
	//  never hold in their free chain, since rpmalloc_heap_free_all unmaps the pages regardless
	uint8_t first_class;
	//! Policies set by the program, reset when the heap is handed to a thread or a first class request: the decommit
	//  policy of its free pages (RPMALLOC_DECOMMIT_*) in the low two bits, see heap_decommit_policy, and the huge
	//  page mode of its huge blocks (RPMALLOC_HUGE_PAGES_*) in the next two, see heap_huge_pages
	uint8_t policy;
	//! Heap ID, zero for the static fallback and orphan heaps
	uint32_t id;
	//! Count of the refills and page retirements of the heap, compared with reaped_activity and idle_activity to
	//  tell whether the heap was used since
	uint32_t activity;
	//! Span of each page type with pages left to initialize
	span_t* span_partial[4];
	//! Spans with every page initialized, of every page type
	span_t* span_full;
	//! Huge block spans of a first class heap, see span_huge_track
	span_t* span_huge;
#if RPMALLOC_HEAP_STATISTICS
	heap_statistics_t stats;
#endif
#if ENABLE_STATISTICS
	//! Allocation counters of each size class
	heap_size_use_t size_use[SIZE_CLASS_COUNT];
	//! Span map calls of each page type, PAGE_HUGE included. The current span use is computed when read
	uint32_t span_map_calls[5];
	//! Live huge blocks the heap allocated. Any thread frees a huge block and lowers the count through the heap of
	//  its span, so it is atomic, and it stays with the heap when the heap is released or reused like size_use
	atomic_size_t huge_block_count;
#if ENABLE_LEAK_DETECTION
	//! Blocks in the heap level thread free lists, raised before a push and lowered once a collect took them, so it
	//  never reads below the list sizes. The leak detection reads it, as the owner hands collected blocks back to the
	//  program, which overwrites their links, while a walk of the lists would follow them
	atomic_size_t thread_free_count;
#endif
#endif
};

_Static_assert(sizeof(page_t) <= PAGE_HEADER_SIZE, "Invalid page header size");
_Static_assert(sizeof(span_t) <= SPAN_HEADER_SIZE, "Invalid span header size");
_Static_assert(sizeof(page_slot_t) == (1 << SPAN_SLOT_ENTRY_SHIFT), "Invalid slot table entry size");
_Static_assert((SPAN_HEADER_SIZE >> SPAN_SLOT_ENTRY_SHIFT) <= SPAN_SMALL_FIRST_PAGE,
               "Span header overlays the slot table entries of used small pages");
_Static_assert((SPAN_HEADER_SIZE >> SPAN_SLOT_ENTRY_SHIFT) <=
                   ((SPAN_FIRST_PAGE * MEDIUM_SMALL_PAGE_SIZE) >> SPAN_SLOT_SHIFT),
               "Span header overlays the slot table entries of used pages");
_Static_assert(SPAN_SMALL_METADATA_SIZE <= (SPAN_SMALL_FIRST_PAGE * SMALL_PAGE_SIZE),
               "Small span metadata overlaps pages");
_Static_assert((SPAN_PAGE_ARRAY_OFFSET + ((SPAN_SIZE / MEDIUM_SMALL_PAGE_SIZE) * PAGE_HEADER_SIZE)) <=
                   (SPAN_FIRST_PAGE * MEDIUM_SMALL_PAGE_SIZE),
               "Span metadata overlaps pages");
// An aligned huge block starts at the first multiple of the alignment past the header, below the maximum alignment
_Static_assert((RPMALLOC_MAX_ALIGNMENT <= (SPAN_HEAD_SLOT_COUNT << SPAN_SLOT_SHIFT)),
               "Huge block span head slots do not cover the largest alignment");
_Static_assert(HUGE_HEADER_SIZE <= (SPAN_HEAD_SLOT_COUNT << SPAN_SLOT_SHIFT), "Huge block span header too large");
_Static_assert(!(PAGE_COLOR_STEP & (PAGE_COLOR_STEP - 1)) && !(PAGE_COLOR_COUNT & (PAGE_COLOR_COUNT - 1)) &&
                   ((PAGE_COLOR_STEP * PAGE_COLOR_COUNT) <= SMALL_PAGE_SIZE) && (PAGE_COLOR_STEP >= SMALL_GRANULARITY),
               "Cache color offsets must stay in the first slot of a page and keep the block alignment");
_Static_assert(((SMALL_PAGE_SIZE >> SPAN_SLOT_SHIFT) == 1) &&
                   ((MEDIUM_SMALL_PAGE_SIZE >> SPAN_SLOT_SHIFT) == (1 << (2 + (2 * PAGE_MEDIUM_SMALL)))) &&
                   ((MEDIUM_LARGE_PAGE_SIZE >> SPAN_SLOT_SHIFT) == (1 << (2 + (2 * PAGE_MEDIUM_LARGE)))) &&
                   ((LARGE_PAGE_SIZE >> SPAN_SLOT_SHIFT) == (1 << (2 + (2 * PAGE_LARGE)))),
               "Slot count per page does not match page_set_key");
_Static_assert((MEDIUM_LARGE_SIZE_CLASS_COUNT <= 16) && (LARGE_SIZE_CLASS_COUNT <= 16), "Too many classes for a mask");
_Static_assert(sizeof(heap_t) <= 4096, "Invalid heap size");
#if !ENABLE_STATISTICS && !RPMALLOC_HEAP_STATISTICS
// Two heaps are carved from a heap block of a 4KiB page
_Static_assert(sizeof(heap_t) <= 2048, "Heap does not fit in 2KiB");
#endif
_Static_assert(offsetof(heap_t, local_free) == HEAP_ALIGNMENT, "Remotely accessed heap fields must fill one line");

//! Decommit policy of the free pages of a heap
static inline uint32_t
heap_decommit_policy(const heap_t* heap) {
	return heap->policy & 3U;
}

//! Huge page mode of the huge blocks of a heap
static inline uint32_t
heap_huge_pages(const heap_t* heap) {
	return (heap->policy >> 2) & 3U;
}

////////////
///
/// Global data
///
//////

//! Thread heap of a thread without a heap of its own. Its id is 0, which sends its allocations down the path that
//  gives the thread a heap
static RPMALLOC_CACHE_ALIGNED heap_t global_heap_fallback;
//! Heap owning the orphan pages, which no thread owns
static RPMALLOC_CACHE_ALIGNED heap_t global_heap_orphan;
//! Always the fallback heap
static heap_t* global_heap_default = &global_heap_fallback;
//! Lists of heaps, changed under the heap lock. They fill one cache line apart from the lock, so the threads waiting
//  on the lock do not read the line a lock section changes
typedef struct heap_list_t {
	//! Released thread heaps, a stack linked through the heap next pointer. They may hold live blocks, so they are
	//  handed only to thread heap requests: rpmalloc_heap_free_all of a first class heap would free those blocks
	heap_t* queue;
	//! Oldest queued heap no orphan pass has taken, null if every queued heap is orphaned or being orphaned. The
	//  queue changes only at its top, so the heaps below this one are orphaned, or are once the passes that took them
	//  are done, and the heaps above it were released later
	heap_t* orphan_next;
	//! Queued heap up to which the heaps from orphan_next are linked to the heap above through their prev pointer,
	//  for the orphan pass to walk up. Heaps released since are linked by the next pass, walking down from the top,
	//  so a release or an adoption writes no line of another heap
	heap_t* orphan_linked;
	//! Release time of orphan_next, kept here so a release reads no line of another heap to tell that no heap is due
	//  to be orphaned
	uint64_t orphan_next_ms;
	//! Latest release time of a heap, the release times of the queue do not decrease towards its top
	uint64_t release_ms;
	//! Released first class heaps that may hold live blocks, handed to thread heap requests once the queue is empty.
	//  Never orphaned, so kept off the queue the orphan pass walks
	heap_t* queue_first_class;
	//! Never used heaps carved from a shared heap block, for any request
	heap_t* pristine;
	//! In use heaps
	heap_t* used;
} heap_list_t;
_Static_assert(sizeof(heap_list_t) <= RPMALLOC_CACHE_LINE_SIZE, "Heap lists do not fit in a cache line");
static RPMALLOC_CACHE_ALIGNED heap_list_t global_heap_list;
//! Released first class heaps holding no live block. A first class heap takes no page of another heap, so such a heap
//  holds no block at all and is handed to any request before a pristine heap, keeping its free pages
static heap_t* global_heap_queue_first_class_empty;
#define global_heap_queue global_heap_list.queue
#define global_heap_orphan_next global_heap_list.orphan_next
#define global_heap_orphan_next_ms global_heap_list.orphan_next_ms
#define global_heap_release_ms global_heap_list.release_ms
#define global_heap_queue_first_class global_heap_list.queue_first_class
#define global_heap_orphan_linked global_heap_list.orphan_linked
#define global_heap_pristine global_heap_list.pristine
#define global_heap_used global_heap_list.used
#if RPMALLOC_FIRST_CLASS_HEAPS
//! Flag in heap_t::first_class of a first class heap with its own memory interface or page name
#define HEAP_CONFIGURED 2
//! Memory interface and page name of a heap acquired with rpmalloc_heap_acquire_ex
typedef struct heap_config_entry_t heap_config_entry_t;
struct heap_config_entry_t {
	heap_t* heap;
	const rpmalloc_interface_t* memory_interface;
	const char* page_name;
	heap_config_entry_t* next;
};
//! Configurations of the heaps acquired with rpmalloc_heap_acquire_ex, changed and walked under the heap lock
static heap_config_entry_t* global_heap_config;
//! Block of configuration entries, mapped with the global memory interface rather than allocated from a heap, where
//  rpmalloc_heap_free_all of a heap set as the thread heap could free them
typedef struct heap_config_block_t heap_config_block_t;
struct heap_config_block_t {
	heap_config_block_t* next;
	size_t offset;
	size_t mapped_size;
};
//! Free configuration entries and the blocks they are carved from, under the heap lock. The blocks are unmapped at
//  finalize with unmap_on_finalize
static heap_config_entry_t* global_heap_config_free;
static heap_config_block_t* global_heap_config_block;
//! Released heaps with their own memory interface or page name still holding live blocks, linked both ways, never
//  handed out while retired (see rpmalloc_heap_acquire_ex). Swept for the blocks other threads free, one heap per heap
//  release or thread collect or trim call, and queued for reuse once they hold no live block, see heap_retired_sweep.
//  Freed at finalize with unmap_on_finalize
static heap_t* global_heap_configured;
#endif
//! Set while a thread maps and carves a heap block, so concurrent thread starts wait for the carved heaps instead of
//  each mapping a block. A memory interface callback must not allocate through rpmalloc on the creating thread, a
//  nested heap creation would wait on this flag and deadlock
static int global_heap_creating;
//! Lock of the heap lists, alone in its cache line as the threads waiting on it keep reading the line. With first
//  class heaps the line also holds the retired heap the next sweep looks at, null for the first one, read and written
//  only by a sweep holding the lock and written only when it changes, so no line the map and commit paths read is
//  written by the sweeps
typedef struct heap_lock_t {
	atomic_uintptr_t value;
#if RPMALLOC_FIRST_CLASS_HEAPS
	heap_t* configured_sweep;
	uint8_t padding[RPMALLOC_CACHE_LINE_SIZE - sizeof(atomic_uintptr_t) - sizeof(heap_t*)];
#else
	uint8_t padding[RPMALLOC_CACHE_LINE_SIZE - sizeof(atomic_uintptr_t)];
#endif
} heap_lock_t;
static RPMALLOC_CACHE_ALIGNED heap_lock_t global_heap_lock_line;
#define global_heap_lock global_heap_lock_line.value
#define global_heap_configured_sweep global_heap_lock_line.configured_sweep
//! Set while released heaps are queued, bit 0 for the thread heap queue and bit 1 for the first class heap queues,
//  and bit 2 while configured heaps are retired. Written under the heap lock and read without it, by a releasing heap
//  deciding whether to trim its pages now and by the thread collect and trim calls deciding whether to sweep
static RPMALLOC_CACHE_ALIGNED atomic_uint global_heap_queued;
//! Set when a free left its blocks in the list of an orphaned heap as the heap lock was held for too long, or queued a
//  page to an orphaned heap, until the blocks left are freed again, see heap_orphaned_flush_left
static atomic_uint global_heap_blocks_left;

//! A read-modify-write, for the exchange clearing the flag to see the blocks of every thread that set it since the last
static inline void
heap_blocks_left_set(void) {
	(void)atomic_fetch_or_explicit(&global_heap_blocks_left, 1, memory_order_release);
}

//! Heaps threads took from the queue of released heaps, counted under the heap lock. Each moves the heaps below it up
static uint32_t global_heap_adopted;
static atomic_uint global_heap_id = 1;
//! Global initialization state. The first allocation of any thread can run rpmalloc_initialize, so threads can race
//  to it: one performs the global setup while the others wait, as they must never allocate against a partially
//  written global_config. The release store of DONE publishes the global_config writes to the threads observing it
#define RPMALLOC_INIT_UNINIT 0
#define RPMALLOC_INIT_RUNNING 1
#define RPMALLOC_INIT_DONE 2
static atomic_int global_rpmalloc_init_state;
//! Memory interface in use, a copy of the one passed to the initialization, which can then be const or short-lived.
//  Spans compare interfaces by address to tell the global interface from the one of a configured heap, so an interface
//  passed to rpmalloc_heap_acquire_ex configures the heap also if it was passed to the initialization
static rpmalloc_interface_t global_memory_interface_copy;
#define global_memory_interface ((const rpmalloc_interface_t*)&global_memory_interface_copy)
static rpmalloc_config_t global_config = {.enable_thp = ENABLE_THP};
//! Set when the module is unloaded or the process exits, the thread destructor is not registered again
static int global_module_detached;

//! Size classes, block size and block count per page. Class 0, of zero size requests, duplicates class 1
#define SCLASS(n) {(n * SMALL_GRANULARITY), SMALL_PAGE_SIZE / (n * SMALL_GRANULARITY)}
#define MSCLASS(n) {(n * SMALL_GRANULARITY), MEDIUM_SMALL_PAGE_SIZE / (n * SMALL_GRANULARITY)}
#define MLCLASS(n) {(n * SMALL_GRANULARITY), MEDIUM_LARGE_PAGE_SIZE / (n * SMALL_GRANULARITY)}
#define LCLASS(n) {(n * SMALL_GRANULARITY), LARGE_PAGE_SIZE / (n * SMALL_GRANULARITY)}
static const size_class_t global_size_class[SIZE_CLASS_COUNT] = {
    SCLASS(1),     SCLASS(1),     SCLASS(2),      SCLASS(3),      SCLASS(4),      SCLASS(5),      SCLASS(6),
    SCLASS(7),     SCLASS(8),     SCLASS(9),      SCLASS(10),     SCLASS(11),     SCLASS(12),     SCLASS(13),
    SCLASS(14),    SCLASS(15),    SCLASS(16),     SCLASS(17),     SCLASS(18),     SCLASS(19),     SCLASS(20),
    SCLASS(21),    SCLASS(22),    SCLASS(23),     SCLASS(24),     SCLASS(25),     SCLASS(26),     SCLASS(27),
    SCLASS(28),    SCLASS(29),    SCLASS(30),     SCLASS(31),     SCLASS(32),     SCLASS(33),     SCLASS(34),
    SCLASS(35),    SCLASS(36),    SCLASS(37),     SCLASS(38),     SCLASS(39),     SCLASS(40),     SCLASS(41),
    SCLASS(42),    SCLASS(43),    SCLASS(44),     SCLASS(45),     SCLASS(46),     SCLASS(47),     SCLASS(48),
    SCLASS(49),    SCLASS(50),    SCLASS(51),     SCLASS(52),     SCLASS(53),     SCLASS(54),     SCLASS(55),
    SCLASS(56),    SCLASS(57),    SCLASS(58),     SCLASS(59),     SCLASS(60),     SCLASS(61),     SCLASS(62),
    SCLASS(63),    SCLASS(64),    SCLASS(80),     SCLASS(96),     SCLASS(112),    SCLASS(128),    SCLASS(160),
    SCLASS(192),   SCLASS(224),   SCLASS(256),    MSCLASS(320),   MSCLASS(384),   MSCLASS(448),   MSCLASS(512),
    MSCLASS(640),  MSCLASS(768),  MSCLASS(896),   MSCLASS(1024),  MSCLASS(1280),  MSCLASS(1536),  MSCLASS(1792),
    MSCLASS(2048), MLCLASS(2560), MLCLASS(3072),  MLCLASS(3584),  MLCLASS(4096),  MLCLASS(5120),  MLCLASS(6144),
    MLCLASS(7168), MLCLASS(8192), MLCLASS(10240), MLCLASS(12288), MLCLASS(14336), MLCLASS(16384), LCLASS(20480),
    LCLASS(24576), LCLASS(28672), LCLASS(32768),  LCLASS(40960),  LCLASS(49152),  LCLASS(57344),  LCLASS(65536),
    LCLASS(81920), LCLASS(98304), LCLASS(114688), LCLASS(131072)};

#ifndef PAGE_FULL_RETAIN
//! Number of pages without free blocks a refill moves to the back of the available list before marking pages full
#define PAGE_FULL_RETAIN 2
#endif

#ifndef PAGE_UNUSED_RETAIN
//! Memory, in pages of the medium-large and of the large page type, a heap keeps in the last available pages of size
//  classes without a block in use when it commits memory for another class, see heap_retire_unused_page
#define PAGE_UNUSED_RETAIN 1
#endif

#ifndef PAGE_DECOMMIT_DELAY_MS
//! Length in ms of the decommit window of free pages, shortened while more heaps free pages than there are
//  processors (see heap_page_decommit_delay). Free pages a heap holds unused through a whole window are decommitted
//  beyond the retain count. The delay keeps allocate/free cycles from decommitting and faulting in the same pages
#define PAGE_DECOMMIT_DELAY_MS 250
#endif
#ifndef PAGE_DECOMMIT_LIMIT_FACTOR
//! Multiple of the overflow threshold at which free pages are taken from a heap right away within a decommit window,
//  bounding the committed memory a heap can hold in free pages
#define PAGE_DECOMMIT_LIMIT_FACTOR 4
#endif
#ifndef PAGE_SHARE_DELAY_MS
//! Time in ms the free pages a thread heap gives up, at the end of a decommit window or at the hard limit, stay
//  committed in the shared free pages for any thread heap to take before they are decommitted, see
//  heap_page_free_share. A program whose threads free large amounts and allocate them again shortly after, as the
//  ThinLTO backends of a linker each freeing a module and building the next, then reuses the memory rather than
//  faulting it in again, and one thread reuses what another gave up. Zero decommits the pages right away instead
#define PAGE_SHARE_DELAY_MS 1000
#endif
#if !ENABLE_DECOMMIT
// The shared pages are pages the thread heaps would decommit
#undef PAGE_SHARE_DELAY_MS
#define PAGE_SHARE_DELAY_MS 0
#endif
#ifndef PAGE_SHARE_USED_PERCENT
//! Most memory the shared free pages hold, in percent of the memory committed in the other pages of thread heaps, but
//  at least PAGE_SHARE_MIN_SIZE and at most PAGE_SHARE_MAX_SIZE bytes. Nothing decommits the shared pages of a
//  program that stops freeing and taking pages, so this bounds what a program that freed most of its memory keeps
#define PAGE_SHARE_USED_PERCENT 20
#endif
#ifndef PAGE_SHARE_MIN_SIZE
#define PAGE_SHARE_MIN_SIZE (64 * 1024 * 1024)
#endif
#ifndef PAGE_SHARE_MAX_SIZE
#define PAGE_SHARE_MAX_SIZE (1024 * 1024 * 1024)
#endif
#ifndef PAGE_SHARE_SWEEP_SIZE
//! Bytes of unused shared pages one allocation or free decommits before it leaves the rest to the next
#define PAGE_SHARE_SWEEP_SIZE (16 * 1024 * 1024)
#endif

//! Free page count of each page type at which taking a new page of another type decommits free pages of the type,
//  and which times PAGE_DECOMMIT_LIMIT_FACTOR bounds the free committed pages within a decommit window. All ones for
//  a page type that cannot be decommitted, smaller than the page size or with decommit disabled, set at initialization
static uint32_t global_page_free_overflow[5] = {16, 8, 4, 2, 0};

//! Number of free committed pages of each page type a heap keeps for reuse past a decommit window, all ones for a
//  page type that cannot be decommitted
static uint32_t global_page_free_retain[5] = {4, 2, 1, 1, 0};

//! Size of each page type in small page units
static const uint32_t global_page_units[4] = {1, MEDIUM_SMALL_PAGE_SIZE / SMALL_PAGE_SIZE,
                                              MEDIUM_LARGE_PAGE_SIZE / SMALL_PAGE_SIZE,
                                              LARGE_PAGE_SIZE / SMALL_PAGE_SIZE};

//! Page types whose mappings are advised to be backed by transparent huge pages when mapped, PAGE_HUGE for huge
//  block mappings, also in mode "madvise" without enable_thp. Only huge block mappings are: small page spans are
//  advised once their heap uses more than their first huge page, with enable_thp or in mode "always", and spans of
//  the other page types hold the partially used pages of the larger size classes, where huge pages would make the
//  whole huge page of each partially used page resident
static uint32_t global_thp_mask;

//! Page types of span mappings advised against huge pages when mapped, in system mode "always". Small page spans
//  are advised for huge pages again once their heap uses more than their first huge page. Only read where the
//  platform has MADV_HUGEPAGE, and only declared there, clang warns of a global set but never read
#if defined(MADV_HUGEPAGE)
static uint32_t global_thp_nohuge_mask;
#endif
//! Set if the system backs huge block mappings advised for transparent huge pages, whether or not enable_thp is set.
//  Huge blocks then get huge pages by default, and for heaps whose huge page mode is RPMALLOC_HUGE_PAGES_ON
static int os_thp_capable;
//! Set if the system backs every mapping not advised otherwise by transparent huge pages (mode "always")
static int os_thp_always;
//! Set if spans and huge blocks of the OS interface are mapped reserve-only and committed by changing their
//  protection, see rpmalloc_config_t::reserve_only
static int os_reserve_only;
//! Set from the first initialization in reserve-only mode and never cleared, as its spans can outlive a finalize:
//  commits of the OS interface then change the protection. Reserve-only mappings exist on Linux with decommit only
#if defined(__linux__) && ENABLE_DECOMMIT
static int os_reserve_protect;
#endif

//! Index of the first page of a small page span past its first huge page, whose initialization advises the span for
//  huge pages, so a heap using less than a huge page of small pages does not make a whole huge page resident. Zero
//  without transparent huge pages for small page spans, below the first page of any span
static uint32_t global_thp_small_page;

static void*
os_mmap(size_t size, size_t alignment, size_t* offset, size_t* mapped_size);

#if defined(MADV_HUGEPAGE)
//! Advise a mapping for or against huge pages, keeping errno: a kernel without transparent huge pages refuses it
static int
os_advise_huge(void* address, size_t size, int advice) {
	int error = errno;
	int failed = madvise(address, size, advice);
	errno = error;
	return failed;
}
#endif

//! Advise a fresh mapping of the OS interface for or against huge pages by its page type, before anything accesses
//  it. A mapping advised for huge pages is written first: the first access, to its header, would otherwise be a read
//  faulting in the huge zero page, and the write fault after it would split that into small pages instead of
//  allocating a huge page
static void
thp_advise(void* address, size_t size, uint32_t type) {
#if defined(MADV_HUGEPAGE)
	if (global_memory_interface->memory_map != os_mmap)
		return;
	if (global_thp_nohuge_mask & (1U << type)) {
		(void)os_advise_huge(address, size, MADV_NOHUGEPAGE);
	} else if ((global_thp_mask & (1U << type)) && !os_advise_huge(address, size, MADV_HUGEPAGE)) {
		*(volatile uintptr_t*)address = 0;
		__asm__ __volatile__("" ::: "memory");
	}
#else
	(void)sizeof(address);
	(void)sizeof(size);
	(void)sizeof(type);
#endif
}

//! Huge block mapping advice: sized and advised for transparent huge pages
#define HUGE_ADVICE_THP 1
//! Huge block mapping advice: advised against transparent huge pages, the system backs mappings by them otherwise
#define HUGE_ADVICE_NOHUGE 2

//! Transparent huge page advice of the huge blocks of the heap (HUGE_ADVICE_*): its huge page mode where set and the
//  global memory interface is the OS one, else the process configuration
static int
heap_huge_advice(const heap_t* heap) {
	int advice = ((global_thp_mask & (1U << PAGE_HUGE)) != 0) ? HUGE_ADVICE_THP : 0;
	uint32_t mode = heap_huge_pages(heap);
	if (UNEXPECTED(mode != RPMALLOC_HUGE_PAGES_DEFAULT) && (global_memory_interface->memory_map == os_mmap)) {
		if (mode == RPMALLOC_HUGE_PAGES_ON)
			advice = os_thp_capable ? HUGE_ADVICE_THP : 0;
		else
			advice = os_thp_always ? HUGE_ADVICE_NOHUGE : 0;
	}
	return advice;
}

//! Advise a fresh huge block mapping, by the process configuration unless the huge page mode of its heap differs
static void
thp_advise_huge(void* address, size_t size, int advice) {
	int thp = ((advice & HUGE_ADVICE_THP) != 0);
	if (!(advice & HUGE_ADVICE_NOHUGE) && (thp == ((global_thp_mask & (1U << PAGE_HUGE)) != 0))) {
		thp_advise(address, size, PAGE_HUGE);
		return;
	}
#if defined(MADV_HUGEPAGE)
	if (thp) {
		if (!os_advise_huge(address, size, MADV_HUGEPAGE)) {
			*(volatile uintptr_t*)address = 0;
			__asm__ __volatile__("" ::: "memory");
		}
	} else if (advice & HUGE_ADVICE_NOHUGE) {
		(void)os_advise_huge(address, size, MADV_NOHUGEPAGE);
	}
#else
	(void)sizeof(address);
	(void)sizeof(size);
	(void)sizeof(thp);
#endif
}

//! Advise a small page span for huge pages once its heap initializes the first page past its first huge page. The
//  pages before it are already in use in small pages
static NOINLINE void
thp_advise_small_span(span_t* span) {
#if defined(MADV_HUGEPAGE)
	const rpmalloc_interface_t* memory_interface = span->configured ? span->memory_interface : global_memory_interface;
	if (memory_interface->memory_map == os_mmap)
		(void)os_advise_huge(span, SPAN_SIZE, MADV_HUGEPAGE);
#else
	(void)sizeof(span);
#endif
}

//! Set if huge pages are enabled, requested with enable_huge_pages and supported by the system
static int os_huge_pages;
//! Set if rpmalloc manages transparent huge pages for small page spans as well as huge blocks (Linux/Android):
//  without huge pages or disable_thp, the system mode is "always", or "madvise" with enable_thp. Small page spans
//  only use them if a huge page is smaller than a span, huge blocks if it is at most 2MiB
static int os_thp;
//! Size of a transparent huge page
static size_t os_thp_size;
//! log2 of the huge page size, with huge pages enabled
static size_t os_huge_page_shift;
//! OS memory map granularity, at least the huge page size with huge pages enabled
static size_t os_map_granularity;
//! OS memory page size, the huge page size with huge pages enabled
static size_t os_page_size;
#if ENABLE_OVERRIDE
//! OS memory page size also with huge pages enabled, the alignment of valloc and pvalloc. Set before huge pages raise
//  os_page_size, so also by an initialization failing for huge pages, and never cleared
static size_t os_system_page_size;
#endif
//! Set if huge block mappings reserve the address range up to the next multiple of the span size, which the span
//  alignment leaves unusable for other spans and huge blocks, and commit only the block. A cached mapping can then
//  serve a request up to its range and a block grows in place up to it. Off under strict overcommit accounting, which
//  would charge the reserved range, see also os_address_range_limited
static int os_huge_reserve;

//! Check if a resource limit charges the address range of a mapping, which the range huge blocks reserve would use up
//  long before their memory did: the address space limit, and on Linux, Apple platforms and OpenBSD the data size
//  limit, which counts private writable mappings, so not reserve-only ones. A program can set a limit at any time, as
//  one limiting its own memory use does after its first allocations, so the limits are read for every map that would
//  reserve, a system call each next to the ones of the map and its trim
static int
os_address_range_limited(void) {
#if PLATFORM_POSIX
	struct rlimit limit;
#if defined(RLIMIT_AS)
	if (!getrlimit(RLIMIT_AS, &limit) && (limit.rlim_cur != RLIM_INFINITY))
		return 1;
#endif
#if defined(__linux__) || defined(__ANDROID__) || defined(__APPLE__) || defined(__OpenBSD__)
	if (!os_reserve_only && !getrlimit(RLIMIT_DATA, &limit) && (limit.rlim_cur != RLIM_INFINITY))
		return 1;
#endif
#endif
	return 0;
}

//! Address range a huge block mapping of the given size reserves. With transparent huge pages only a block ending on
//  a huge page boundary reserves beyond itself, the fault of its last partial huge page would otherwise fill the whole
//  huge page within the reserved range
static size_t
os_huge_reserve_size(size_t alloc_size, int thp) {
	if (!os_huge_reserve || (thp && (alloc_size & (os_thp_size - 1))))
		return alloc_size;
	size_t reserve_size = (alloc_size + (SPAN_SIZE - 1)) & ~(size_t)(SPAN_SIZE - 1);
	return ((reserve_size > alloc_size) && os_address_range_limited()) ? alloc_size : reserve_size;
}

////////////
///
/// Thread local heap and ID
///
//////

#if defined(_MSC_VER) && !defined(__clang__)
#define _Thread_local __declspec(thread)
#endif
#ifndef TLS_MODEL
#if defined(_MSC_VER) && !defined(__clang__)
#define TLS_MODEL
#elif defined(__ANDROID__)
#if __ANDROID_API__ >= 29 && \
    ((defined(__clang__) && (__clang_major__ >= 17)) || (defined(__NDK_MAJOR__) && (__NDK_MAJOR__ >= 26)))
#define TLS_MODEL __attribute__((tls_model("local-dynamic")))
#else
#define TLS_MODEL
#endif
#elif defined(__linux__) && !defined(__GLIBC__) && defined(__PIC__) && !defined(__PIE__)
//! Shared object without glibc, musl rejects initial-exec TLS in a library loaded with dlopen
#define TLS_MODEL __attribute__((tls_model("local-dynamic")))
#else
#define TLS_MODEL __attribute__((tls_model("initial-exec")))
#endif
#endif
//! Per thread state: the thread heap and the free chain, blocks the thread freed into a page of another heap and
//  has not pushed yet. A cross-thread free into the same page as the previous one is linked into the chain without
//  atomics, and the chain is pushed with one compare and swap when the thread frees into another page, holds
//  THREAD_FREE_CHAIN_LIMIT_BYTES of blocks or reaches a flush point: the allocation slow path,
//  rpmalloc_thread_collect, _collect_unused, _trim, _idle_begin and _finalize, rpmalloc_reap_idle_heaps,
//  rpmalloc_heap_thread_set_current and thread exit. Chained blocks still count as used, so their page cannot be
//  retired while the chain holds them. Heap and chain share one thread local object so the cross-thread free
//  makes a single thread local access
typedef struct thread_context_t {
	//! Thread heap: the fallback heap (id 0) while the thread has none or has left it idle
	heap_t* heap;
	//! Page of the previous cross-thread free and of the chained blocks, kept after the chain is pushed. The
	//  second free in a row into it begins a chain if the thread can batch frees into it, otherwise clears it
	page_t* chain_page;
	block_t* chain_head;
	//! Next pointer of the last chained block, read only while the chain is not empty
	block_t** chain_link;
	uint32_t chain_count;
	//! CHAIN_EXIT_* state of the thread exit push of the chain, see thread_free_chain_register
	uint32_t chain_exit;
	//! Heap left idle by rpmalloc_thread_idle_begin. The thread heap is the fallback heap meanwhile, so an
	//  allocation takes the thread initialize path, which takes this heap back
	heap_t* idle_heap;
	//! Pages of small blocks the thread took for a size class, for heap_get_page_generic to look at the shared pages at
	//  some of them only
	uint32_t small_page_count;
} thread_context_t;

//! Bytes of blocks a free chain holds before it is pushed, bounding what a thread stopping at no flush point (a
//  consumer blocking on a wait) holds back from the owner. The default is above the small page size, so a chain of
//  small blocks is pushed whole, handing the owner the page as one run, while a chain of medium small blocks (1MiB
//  pages) is pushed in parts. Zero disables the limit
#ifndef THREAD_FREE_CHAIN_LIMIT_BYTES
#define THREAD_FREE_CHAIN_LIMIT_BYTES (256 * 1024)
#endif

//! No thread exit push of the chain registered
#define CHAIN_EXIT_UNREGISTERED 0
//! The chain is pushed when the thread exits
#define CHAIN_EXIT_REGISTERED 1
//! The thread has finalized, or on macOS exited, and batches only while it has a heap (on macOS never), as its
//  exit push may not run again
#define CHAIN_EXIT_FINALIZED 2

static _Thread_local thread_context_t global_thread TLS_MODEL = {&global_heap_fallback, 0, 0, 0, 0, 0, 0, 0};

#if PLATFORM_WINDOWS
//! Set on the thread of the first initialization of the process, taken as the main thread by the thread destructor. Kept
//  across a finalize, so another thread initializing the allocator again releases its heap at exit. A thread local
//  flag, as both the thread pointer and the system thread ID are given to later threads once the thread exited
static _Thread_local int global_thread_is_main TLS_MODEL;
//! Set once a thread was taken as the main thread, by the thread initializing the allocator
static int global_main_thread_taken;
#endif

static heap_t*
heap_allocate(int first_class);

static void
heap_release_free_pages(heap_t* heap);

static NOINLINE void
heap_collect_pending_pages(heap_t* heap);

static NOINLINE void
heap_collect_thread_free(heap_t* heap);

static int
heap_has_live_blocks(heap_t* heap);

#if RPMALLOC_FIRST_CLASS_HEAPS
static size_t
heap_retire_pages(heap_t* heap);

static inline void
heap_page_free_commit_dec(heap_t* heap, uint32_t page_type);
#endif

static void
heap_free_all(heap_t* heap);

static void
heap_orphan_pages(heap_t* heap);

static page_t*
heap_orphan_free_pages(heap_t* heap, page_t* chain);

static void
page_orphan_empty_add(page_t* page);

static void
page_trim_memory(page_t* page);

static void
page_orphan_sweep(uint64_t now);

static NOINLINE void
heap_orphaned_flush_left(int wait);

static NOINLINE void
heap_orphan_batch(heap_t** heap, uint32_t count);

static inline int
heap_has_thread_free(heap_t* heap);

static inline void
heap_make_free_page_available(heap_t* heap, uint32_t size_class, page_t* page);

#ifndef HEAP_ORPHAN_DELAY_MS
//! Milliseconds a released heap waits with its pages in the queue of released heaps, for a thread to adopt it,
//  before its pages go to the orphan lists. Also the least interval between sweeps of the orphan lists
#define HEAP_ORPHAN_DELAY_MS 1000
#endif
#ifndef HEAP_ORPHAN_BATCH
//! Most released heaps whose pages one heap release hands to the orphan lists
#define HEAP_ORPHAN_BATCH 4
#endif
#if RPMALLOC_TEST_YIELD_POINTS
//! Orphan delay of test builds, set by the tests
atomic_uint rpmalloc_test_orphan_delay_ms = HEAP_ORPHAN_DELAY_MS;
#define heap_orphan_delay_ms() atomic_load_explicit(&rpmalloc_test_orphan_delay_ms, memory_order_relaxed)
//! Released heaps walked by the orphan passes of test builds, the tests check that a pass is bounded
atomic_uint rpmalloc_test_orphan_pass_walked;
#define test_orphan_pass_walked() atomic_fetch_add_explicit(&rpmalloc_test_orphan_pass_walked, 1, memory_order_relaxed)
#else
#define test_orphan_pass_walked() \
	do {                          \
	} while (0)
#define heap_orphan_delay_ms() HEAP_ORPHAN_DELAY_MS
#endif

static NOINLINE void
heap_page_free_overflow(heap_t* heap, uint32_t page_type);

static NOINLINE void
heap_page_free_overflow_other(heap_t* heap, uint32_t page_type);

//! Check if the decommit window of any page type other than the given one is running
static inline int
heap_page_free_overflow_other_pending(heap_t* heap, uint32_t page_type) {
	uint32_t pending = 0;
	for (uint32_t itype = 0; itype < 4; ++itype)
		pending |= (itype != page_type) ? heap->page_free_overflow_ms[itype] : 0;
	return (pending != 0);
}

//! Coarse monotonic time in milliseconds (no syscall on Linux/vDSO)
static inline uint64_t
monotonic_time_ms(void) {
#if PLATFORM_WINDOWS
	return (uint64_t)GetTickCount64();
#else
	struct timespec ts;
#if defined(CLOCK_MONOTONIC_COARSE)
	clock_gettime(CLOCK_MONOTONIC_COARSE, &ts);
#else
	clock_gettime(CLOCK_MONOTONIC, &ts);
#endif
	return ((uint64_t)ts.tv_sec * 1000ULL) + ((uint64_t)ts.tv_nsec / 1000000ULL);
#endif
}

//! Fast thread ID
static inline uintptr_t
get_thread_id(void) {
#if defined(_WIN32)
	return (uintptr_t)((void*)NtCurrentTeb());
#elif !defined(__APPLE__) && !defined(__CYGWIN__) &&                                                \
    ((defined(__clang__) && (__clang_major__ >= 7)) || ((defined(__GNUC__) && (__GNUC__ >= 5)))) && \
    (defined(__aarch64__) || defined(__x86_64__) || defined(__loongarch__))  // Other archs untested
	void* thp = __builtin_thread_pointer();
	return (uintptr_t)thp;
#else
	uintptr_t tid;
#if defined(__i386__)
	__asm__("movl %%gs:0, %0" : "=r"(tid) : :);
#elif defined(__x86_64__)
#if defined(__MACH__)
	__asm__("movq %%gs:0, %0" : "=r"(tid) : :);
#else
	__asm__("movq %%fs:0, %0" : "=r"(tid) : :);
#endif
#elif defined(__arm__)
	__asm__ volatile("mrc p15, 0, %0, c13, c0, 3" : "=r"(tid));
#elif defined(__aarch64__)
#if defined(__MACH__)
	// tpidr_el0 is always 0 on iOS
	__asm__ volatile("mrs %0, tpidrro_el0" : "=r"(tid));
#else
	__asm__ volatile("mrs %0, tpidr_el0" : "=r"(tid));
#endif
#else
	tid = (uintptr_t)&global_thread;
#endif
	return tid;
#endif
}

#if ENABLE_ASSERTS && RPMALLOC_FIRST_CLASS_HEAPS
//! A first class heap must be used by one thread at a time. Assert builds mark it as used by the calling thread for
//  each heap function and each free into its pages, and assert if another thread holds the mark. Only overlapping
//  use is caught, not threads taking turns. A thread heap has an owner thread and is checked by the page owner
//  asserts instead. Returns non-zero if this call took the mark, zero for a nested use by the thread holding it
static int
heap_use_enter(heap_t* heap) {
	if (!heap || heap->owner_thread || !heap->id)
		return 0;
	uint64_t thread_id = (uint64_t)get_thread_id();
	unsigned int self = (unsigned int)(thread_id ^ (thread_id >> 32)) | 1U;
	unsigned int user = 0;
	if (atomic_compare_exchange_strong_explicit(&heap->debug_user, &user, self, memory_order_acquire,
	                                            memory_order_relaxed))
		return 1;
	rpmalloc_assert(user == self, "First class heap used by two threads at once");
	return 0;
}

static void
heap_use_leave(heap_t* heap, int taken) {
	if (taken)
		atomic_store_explicit(&heap->debug_user, 0, memory_order_release);
}

#define HEAP_USE_ENTER(heap) int heap_use_taken = heap_use_enter(heap)
#define HEAP_USE_LEAVE(heap) heap_use_leave(heap, heap_use_taken)
#define SPAN_DEALLOCATE_BLOCK span_deallocate_block_unchecked
#else
#define HEAP_USE_ENTER(heap) \
	do {                     \
	} while (0)
#define HEAP_USE_LEAVE(heap) \
	do {                     \
	} while (0)
#define SPAN_DEALLOCATE_BLOCK span_deallocate_block
#endif

//! Set the thread heap, owned by the calling thread unless it is the fallback heap. The heap is also the platform
//  key value the thread exit destructor gets
static void
set_thread_heap(heap_t* heap) {
	global_thread.heap = heap;
	if (heap->id != 0)
		heap->owner_thread = get_thread_id();
#if PLATFORM_WINDOWS
	if (fls_key != FLS_OUT_OF_INDEXES)
		FlsSetValue(fls_key, heap);
#else
	if (pthread_key_created)
		pthread_setspecific(pthread_key, heap);
#endif
}

//! Give the calling thread a heap. If the heap block cannot be mapped the thread keeps the fallback heap and the
//  allocation that needed the heap fails
static heap_t*
get_thread_heap_allocate(void) {
	heap_t* heap = heap_allocate(0);
	if (heap)
		set_thread_heap(heap);
	return heap;
}

static inline heap_t*
get_thread_heap(void) {
	return global_thread.heap;
}

//! Size class of a size up to 64 granules (1024 bytes), which is its granule count. Size zero maps to class 0,
//  which duplicates the 16 byte class 1
static inline uint32_t
get_size_class_tiny(size_t size) {
	return (((uint32_t)size + (SMALL_GRANULARITY - 1)) / SMALL_GRANULARITY);
}

//! Size class of a size above 64 granules (1024 bytes), smaller sizes take get_size_class_tiny. Each power of two
//  range of granules has four classes, picked by the two bits below the most significant bit of the last granule
//  index, the granule count minus one. A class of SIZE_CLASS_COUNT or above is huge
static inline uint32_t
get_size_class(size_t size) {
	rpmalloc_assert(size > (SMALL_GRANULARITY * 64), "Tiny size given to the size class of larger sizes");
	uintptr_t last_granule = (size - 1) / SMALL_GRANULARITY;
	const uint32_t most_significant_bit = most_significant_bit_index(last_granule);
	const uint32_t subclass_bits = (last_granule >> (most_significant_bit - 2)) & 0x03;
	const uint32_t class_idx = (uint32_t)((most_significant_bit << 2) + subclass_bits) + 41;
	rpmalloc_assert((class_idx >= SIZE_CLASS_COUNT) || (global_size_class[class_idx].block_size >= size),
	                "Size class misconfiguration");
	rpmalloc_assert((class_idx >= SIZE_CLASS_COUNT) || (global_size_class[class_idx - 1].block_size < size),
	                "Size class misconfiguration");
	return class_idx;
}

static inline page_type_t
get_page_type(uint32_t size_class) {
	if (size_class < SMALL_SIZE_CLASS_COUNT)
		return PAGE_SMALL;
	else if (size_class < (SMALL_SIZE_CLASS_COUNT + MEDIUM_SMALL_SIZE_CLASS_COUNT))
		return PAGE_MEDIUM_SMALL;
	else if (size_class < (SMALL_SIZE_CLASS_COUNT + MEDIUM_SMALL_SIZE_CLASS_COUNT + MEDIUM_LARGE_SIZE_CLASS_COUNT))
		return PAGE_MEDIUM_LARGE;
	else if (size_class < SIZE_CLASS_COUNT)
		return PAGE_LARGE;
	return PAGE_HUGE;
}

static inline size_t
get_page_aligned_size(size_t size) {
	size_t unalign = size % global_config.page_size;
	if (unalign)
		size += global_config.page_size - unalign;
	return size;
}

//! Mapping size of a huge block. With transparent huge pages it is rounded up to whole huge pages if that adds at
//  most an eighth of the size: a partial last huge page is backed by small pages, and a cached mapping decommitted
//  from inside a huge page would fault the rest of it in small pages when committed again. Past that bound, as for
//  a power of two size of a few huge pages plus the block header, the tail stays in small pages rather than taking
//  a whole huge page for a few bytes
static inline size_t
get_huge_aligned_size(size_t size, int thp) {
	if (thp) {
		size_t huge_size = (size + (os_thp_size - 1)) & ~(os_thp_size - 1);
		if ((huge_size - size) <= (size >> 3))
			return huge_size;
	}
	return get_page_aligned_size(size);
}

////////////
///
/// OS entry points
///
//////

//! Name an anonymous mapping (Linux and Android). A no-op if the kernel lacks CONFIG_ANON_VMA_NAME or rejects the name
static void
os_set_page_name_to(void* address, size_t size, const char* name) {
#if defined(__linux__) || defined(__ANDROID__)
	if ((address == MAP_FAILED) || !name)
		return;
	(void)prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, (uintptr_t)address, size, (uintptr_t)name);
#else
	(void)sizeof(size);
	(void)sizeof(address);
	(void)sizeof(name);
#endif
}

static void
os_set_page_name(void* address, size_t size) {
	os_set_page_name_to(address, size, os_huge_pages ? global_config.huge_page_name : global_config.page_name);
}

//! Returned by os_mmap_report when it reported a failure and the map fail callback asks for another try
#define OS_MMAP_RETRY ((void*)-1)

//! Map memory, aligned to the alignment if not zero. Only a map with report_fail set calls the map fail callback, a
//  caller recovering from the failure, as for the speculative target of a huge block remap, does not report it. A
//  reserve map (Linux) has no access until committed, see os_mcommit. A huge page map that fails, as on fragmented
//  physical memory or an exhausted pool, falls back to normal pages on Windows, Apple and Linux, on Linux advised to be
//  backed by transparent huge pages. Windows commits at map time only with decommit disabled, as committed pages count
//  against the commit limit even untouched, and without VirtualAlloc2 (before Windows 10) keeps the alignment padding
//  mapped, returning the part before the block in offset. Other platforms unmap the padding (whole mapping pages) not
//  to hold unusable address space or huge page reservations, offset is zero. Offset is not written without an alignment
static void*
os_mmap_report(size_t size, size_t alignment, size_t* offset, size_t* mapped_size, int report_fail, int reserve) {
	(void)sizeof(reserve);
	size_t map_size = size + alignment;
#if PLATFORM_WINDOWS
#if ENABLE_DECOMMIT
	DWORD do_commit = 0;
	if (global_config.disable_decommit)
		do_commit = MEM_COMMIT;
#else
	DWORD do_commit = MEM_COMMIT;
#endif
	const DWORD base_flags = MEM_RESERVE | do_commit;
	const DWORD large_flag = (os_huge_pages ? MEM_LARGE_PAGES : 0);
	void* ptr = 0;
	if (alignment && os_virtualalloc2) {
		MEM_ADDRESS_REQUIREMENTS reqs;
		memset(&reqs, 0, sizeof(reqs));
		reqs.Alignment = alignment;
		MEM_EXTENDED_PARAMETER param;
		memset(&param, 0, sizeof(param));
		param.Type = MemExtendedParameterAddressRequirements;
		param.Pointer = &reqs;
		map_size = size;
		ptr = os_virtualalloc2(0, 0, map_size, large_flag | base_flags, PAGE_READWRITE, &param, 1);
		if (!ptr && large_flag)
			ptr = os_virtualalloc2(0, 0, map_size, base_flags, PAGE_READWRITE, &param, 1);
	} else {
		ptr = VirtualAlloc(0, map_size, large_flag | base_flags, PAGE_READWRITE);
		if (!ptr && large_flag)
			ptr = VirtualAlloc(0, map_size, base_flags, PAGE_READWRITE);
	}
#else
	int flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_UNINITIALIZED;
#if defined(__APPLE__) && !TARGET_OS_IPHONE && !TARGET_OS_SIMULATOR
	int fd = (int)VM_MAKE_TAG(240U);
	if (os_huge_pages)
		fd |= VM_FLAGS_SUPERPAGE_SIZE_2MB;
	void* ptr = mmap(0, map_size, PROT_READ | PROT_WRITE, flags, fd, 0);
	if (((ptr == MAP_FAILED) || !ptr) && os_huge_pages) {
		ptr = mmap(0, map_size, PROT_READ | PROT_WRITE, flags, (int)VM_MAKE_TAG(240U), 0);
	}
#elif defined(MAP_HUGETLB)
	int huge_flags = 0;
	if (os_huge_pages) {
		huge_flags = MAP_HUGETLB;
#if defined(MAP_HUGE_SHIFT)
		// The system default huge page size can be another, unusable size like 1GiB
		if (os_huge_page_shift)
			huge_flags |= (int)(os_huge_page_shift << MAP_HUGE_SHIFT);
#endif
	}
	int prot = reserve ? PROT_NONE : (PROT_READ | PROT_WRITE);
	void* ptr = mmap(0, map_size, prot | PROT_MAX(PROT_READ | PROT_WRITE), huge_flags | flags, -1, 0);
#if defined(MADV_HUGEPAGE)
	if ((ptr == MAP_FAILED || !ptr) && os_huge_pages) {
		ptr = mmap(0, map_size, PROT_READ | PROT_WRITE, flags, -1, 0);
		if (ptr && (ptr != MAP_FAILED)) {
			(void)os_advise_huge(ptr, map_size, MADV_HUGEPAGE);
		}
	}
#endif
	os_set_page_name(ptr, map_size);
#elif defined(MAP_ALIGNED)
	const size_t align = (sizeof(size_t) * 8) - (size_t)(__builtin_clzl(size - 1));
	void* ptr = mmap(0, map_size, PROT_READ | PROT_WRITE, (os_huge_pages ? MAP_ALIGNED(align) : 0) | flags, -1, 0);
#elif defined(MAP_ALIGN)
	caddr_t base = (os_huge_pages ? (caddr_t)(4 << 20) : 0);
	void* ptr = mmap(base, map_size, PROT_READ | PROT_WRITE, (os_huge_pages ? MAP_ALIGN : 0) | flags, -1, 0);
#else
	void* ptr = mmap(0, map_size, PROT_READ | PROT_WRITE, flags, -1, 0);
#endif
	if (ptr == MAP_FAILED)
		ptr = 0;
#endif
	if (!ptr) {
		if (!report_fail)
			return 0;
		if (global_memory_interface->map_fail_callback) {
			return global_memory_interface->map_fail_callback(map_size) ? OS_MMAP_RETRY : 0;
		} else {
			rpmalloc_assert(ptr != 0, "Failed to map more virtual memory");
		}
		return 0;
	}
	if (alignment) {
		size_t padding = ((uintptr_t)ptr & (uintptr_t)(alignment - 1));
		if (padding)
			padding = alignment - padding;
		rpmalloc_assert(padding <= alignment, "Internal failure in padding");
		rpmalloc_assert(!(padding % 8), "Internal failure in padding");
#if !PLATFORM_WINDOWS
		if (padding)
			munmap(ptr, padding);
		ptr = pointer_offset(ptr, padding);
		if (alignment - padding)
			munmap(pointer_offset(ptr, size), alignment - padding);
		*offset = 0;
		map_size = size;
#else
		ptr = pointer_offset(ptr, padding);
		*offset = padding;
#endif
	}
	*mapped_size = map_size;
#if ENABLE_STATISTICS
	size_t page_count = map_size / global_config.page_size;
	size_t page_mapped_current =
	    atomic_fetch_add_explicit(&global_statistics.page_mapped, page_count, memory_order_relaxed) + page_count;
	size_t page_mapped_peak = atomic_load_explicit(&global_statistics.page_mapped_peak, memory_order_relaxed);
	while (page_mapped_current > page_mapped_peak) {
		if (atomic_compare_exchange_weak_explicit(&global_statistics.page_mapped_peak, &page_mapped_peak,
		                                          page_mapped_current, memory_order_relaxed, memory_order_relaxed))
			break;
	}
#endif
	return ptr;
}

static int
huge_cache_release(uint64_t* start);

//! Map with the default interface, trying again without the cached huge block mappings if that fails: their memory, or
//  their address range, can be what the system or a resource limit has no room for. Keeps errno if it then succeeds
static void*
os_mmap_release(size_t size, size_t alignment, size_t* offset, size_t* mapped_size, int report_fail, int reserve) {
	int error = errno;
	void* ptr;
	// A loop, as the callback can ask for another try until some other thread or process has freed memory
	do {
		ptr = os_mmap_report(size, alignment, offset, mapped_size, 0, reserve);
		if (EXPECTED(ptr != 0))
			break;
		uint64_t start = 0;
		if (huge_cache_release(&start))
			ptr = os_mmap_report(size, alignment, offset, mapped_size, 0, reserve);
		if (!ptr && report_fail)
			ptr = os_mmap_report(size, alignment, offset, mapped_size, 1, reserve);
	} while (ptr == OS_MMAP_RETRY);
	if (ptr)
		errno = error;
	return ptr;
}

static void*
os_mmap(size_t size, size_t alignment, size_t* offset, size_t* mapped_size) {
	return os_mmap_release(size, alignment, offset, mapped_size, 1, 0);
}

//! Check if memory mapped now is committed on demand by the memory commit function, decided for each span and block
//  at map time. The Windows OS map leaves memory uncommitted exactly then, other platforms map it accessible unless
//  mapped reserve-only
static inline int
os_commit_on_demand(void) {
#if ENABLE_DECOMMIT
	return global_config.disable_decommit ? 0 : 1;
#else
	return 0;
#endif
}

#ifndef HUGE_CACHE_UNMAP_WAIT_MS
//! Most milliseconds a thread out of memory waits for the memory other threads are unmapping or decommitting
#define HUGE_CACHE_UNMAP_WAIT_MS 200
#endif
#if RPMALLOC_TEST_YIELD_POINTS
//! The wait of test builds, raised by the tests holding an unmap
atomic_uint rpmalloc_test_huge_unmap_wait_ms = HUGE_CACHE_UNMAP_WAIT_MS;
#define huge_cache_unmap_wait_ms() atomic_load_explicit(&rpmalloc_test_huge_unmap_wait_ms, memory_order_relaxed)
#else
#define huge_cache_unmap_wait_ms() HUGE_CACHE_UNMAP_WAIT_MS
#endif

//! Wait for the threads counted as giving memory back to the system. The start time is taken by the first wait of a
//  thread, for a bound on all of them. Returns non-zero once the time is over
static int
memory_release_wait(const atomic_uint* count, uint64_t* start) {
	uint32_t spin = 0;
	while (atomic_load_explicit(count, memory_order_acquire)) {
		wait_spin(&spin);
		if (spin < WAIT_SPIN_YIELD_THRESHOLD)
			continue;
		uint64_t now = monotonic_time_ms();
		if (!*start)
			*start = now;
		else if ((now - *start) >= huge_cache_unmap_wait_ms())
			return 1;
	}
	return 0;
}

//! End the count of a thread giving memory back
static void
memory_release_end(atomic_uint* count) {
	atomic_fetch_sub_explicit(count, 1, memory_order_release);
}

//! Set if a decommit gives back what the system charged for a commit, which can then make room for another commit.
//  Linux charges a writable private mapping, with reserve-only the parts once committed, until it is unmapped
#if ENABLE_DECOMMIT && (PLATFORM_WINDOWS || (RPMALLOC_TEST_YIELD_POINTS && ENABLE_STATISTICS))
#define OS_DECOMMIT_UNCHARGES 1
//! Threads decommitting free memory they took off the lists shared by the heaps, raised before it is gone from them
static atomic_uint global_shared_decommitting;
#define shared_decommit_begin() atomic_fetch_add_explicit(&global_shared_decommitting, 1, memory_order_relaxed)
#define shared_decommit_end() memory_release_end(&global_shared_decommitting)
#else
#define OS_DECOMMIT_UNCHARGES 0
#define shared_decommit_begin() \
	do {                        \
	} while (0)
#define shared_decommit_end() \
	do {                      \
	} while (0)
#endif

static void
shared_memory_trim(void);

#if ENABLE_DECOMMIT
//! Commit memory of the default interface, without reporting a failure. Returns non-zero on failure
static inline int
os_commit(void* address, size_t size) {
#if RPMALLOC_TEST_YIELD_POINTS && ENABLE_STATISTICS
	size_t limit = atomic_load_explicit(&rpmalloc_test_commit_limit, memory_order_relaxed);
	size_t active = atomic_load_explicit(&global_statistics.page_active, memory_order_relaxed);
	if (limit && (((active * global_config.page_size) + size) > limit))
		return 1;
#endif
#if PLATFORM_WINDOWS
	return !VirtualAlloc(address, size, MEM_COMMIT, PAGE_READWRITE);
#elif defined(__linux__)
	return os_reserve_protect && mprotect(address, size, PROT_READ | PROT_WRITE);
#else
	(void)sizeof(address);
	(void)sizeof(size);
	return 0;
#endif
}

//! Commit memory of the default interface again after a commit failed, once the memory nothing uses is given back: the
//  cached huge block mappings, and where that helps the shared free pages and the memory of exited threads. Threads
//  failing together wait for what the others are giving back. The caller holds no lock. Returns non-zero on failure
static NOINLINE int
os_commit_release(void* address, size_t size) {
	uint64_t start = 0;
	(void)huge_cache_release(&start);
#if OS_DECOMMIT_UNCHARGES
	if (!os_commit(address, size))
		return 0;
	shared_memory_trim();
	memory_release_wait(&global_shared_decommitting, &start);
#endif
	return os_commit(address, size);
}
#endif

//! Give back the memory nothing uses if the commit fails, and try again
#define OS_COMMIT_RELEASE 1
//! Report a failure to the map fail callback of the program, which can ask for another try
#define OS_COMMIT_REPORT 2

//! Commit a range of a mapping committed on demand. Callers go by the commit model recorded at map time rather than the
//  live disable_decommit flag (see os_mdecommit): memory mapped uncommitted must be committed before use whatever the
//  flag is now. On Linux, once spans were mapped reserve-only, a commit gives the pages access, which takes the commit
//  charge and can fail under strict overcommit accounting or a data size limit, as a commit can on Windows. With
//  OS_COMMIT_RELEASE it is then tried again after giving back the memory nothing uses, see os_commit_release, and with
//  OS_COMMIT_REPORT a failure is reported. Without it the caller goes on another way, and errno is kept. On Apple,
//  pages decommitted with MADV_FREE_REUSABLE are marked for reuse to count towards the process footprint again,
//  accessible whether that fails or not
static int
os_mcommit_flags(void* address, size_t size, int flags) {
	(void)sizeof(flags);
#if ENABLE_DECOMMIT
	// Before the first try, which sets it
	int error = errno;
	if (UNEXPECTED(os_commit(address, size) != 0)) {
		// A loop, as for a map
		while (!(flags & OS_COMMIT_RELEASE) || os_commit_release(address, size)) {
			if (!(flags & OS_COMMIT_REPORT)) {
				errno = error;
				return 1;
			}
			if (!global_memory_interface->map_fail_callback) {
#if PLATFORM_WINDOWS
				rpmalloc_assert(0, "Failed to commit virtual memory block");
#endif
				return 1;
			}
			if (!global_memory_interface->map_fail_callback(size))
				return 1;
		}
		errno = error;
	}
#if defined(MADV_FREE_REUSE)
	while ((madvise(address, size, MADV_FREE_REUSE) == -1) && (errno == EAGAIN))
		errno = 0;
#endif
#if ENABLE_STATISTICS
	size_t page_count = size / global_config.page_size;
	atomic_fetch_add_explicit(&global_statistics.page_commit, page_count, memory_order_relaxed);
	size_t page_active_current =
	    atomic_fetch_add_explicit(&global_statistics.page_active, page_count, memory_order_relaxed) + page_count;
	size_t page_active_peak = atomic_load_explicit(&global_statistics.page_active_peak, memory_order_relaxed);
	while (page_active_current > page_active_peak) {
		if (atomic_compare_exchange_weak_explicit(&global_statistics.page_active_peak, &page_active_peak,
		                                          page_active_current, memory_order_relaxed, memory_order_relaxed))
			break;
	}
#endif
#endif
	(void)sizeof(address);
	(void)sizeof(size);
	return 0;
}

static int
os_mcommit(void* address, size_t size) {
	return os_mcommit_flags(address, size, OS_COMMIT_RELEASE | OS_COMMIT_REPORT);
}

//! Commit memory of a huge block, with the given flags if the interface is the default one
static inline int
huge_commit(const rpmalloc_interface_t* memory_interface, void* address, size_t size, int flags) {
	if (memory_interface->memory_commit == os_mcommit)
		return os_mcommit_flags(address, size, flags);
	return memory_interface->memory_commit(address, size);
}

//! Set if pages decommitted by os_mdecommit read as zero once committed again: Windows decommits them and Linux
//  discards private anonymous pages with MADV_DONTNEED. Other platforms may keep the old content (Apple and the
//  BSDs only advise the kernel that the pages can be reclaimed)
#if PLATFORM_WINDOWS || defined(__linux__) || defined(__ANDROID__)
#define OS_DECOMMIT_ZEROES 1
#else
#define OS_DECOMMIT_ZEROES 0
#endif

//! Decommit a range of a mapping committed on demand. Unlike os_mcommit it honors the live disable_decommit flag, which
//  a failed decommit of a Linux huge page mapping sets to keep the pages committed and stop further attempts, as
//  MADV_DONTNEED supports huge page mappings only from Linux 5.18. Apple uses MADV_FREE_REUSABLE: given MADV_DONTNEED
//  it only deactivates pages, lowering neither the resident size nor the footprint while touching them again still
//  faults, but reusable pages leave the footprint at once and are reclaimed under memory pressure. Pages of a
//  reserve-only mapping keep their access: taking it away would not return the commit charge of written pages, which
//  Linux keeps until the range is unmapped, and would split the mapping at each decommitted range, up to
//  vm.max_map_count where commits start to fail
static int
os_mdecommit(void* address, size_t size) {
#if ENABLE_DECOMMIT
	if (global_config.disable_decommit)
		return 1;
#if PLATFORM_WINDOWS
	if (!VirtualFree(address, size, MEM_DECOMMIT)) {
		rpmalloc_assert(0, "Failed to decommit virtual memory block");
		return 1;
	}
#else
#if defined(MADV_FREE_REUSABLE)
	int ret;
	while ((ret = madvise(address, size, MADV_FREE_REUSABLE)) == -1 && (errno == EAGAIN))
		errno = 0;
	if ((ret == -1) && (errno != 0)) {
#elif defined(MADV_DONTNEED)
	if (madvise(address, size, MADV_DONTNEED)) {
#elif defined(MADV_PAGEOUT)
	if (madvise(address, size, MADV_PAGEOUT)) {
#elif defined(MADV_FREE)
	if (madvise(address, size, MADV_FREE)) {
#else
	if (posix_madvise(address, size, POSIX_MADV_DONTNEED)) {
#endif
#if defined(__linux__)
		if (os_huge_pages) {
			global_config.disable_decommit = 1;
			return 1;
		}
#endif
		rpmalloc_assert(0, "Failed to decommit virtual memory block");
		return 1;
	}
#endif
#if ENABLE_STATISTICS
	size_t page_count = size / global_config.page_size;
	atomic_fetch_add_explicit(&global_statistics.page_decommit, page_count, memory_order_relaxed);
	statistics_sub_saturating(&global_statistics.page_active, page_count);
#endif
#else
	(void)sizeof(address);
	(void)sizeof(size);
#endif
	return 0;
}

//! Release the physical memory of a range of an OS interface mapping, keeping it committed and accessible, for a trim
//  of pages that are not decommitted and so not committed again before reuse. The content becomes undefined
static int
os_mpurge(void* address, size_t size) {
#if PLATFORM_WINDOWS
	return VirtualAlloc(address, size, MEM_RESET, PAGE_READWRITE) ? 0 : 1;
#elif defined(MADV_FREE_REUSABLE)
	int ret;
	while ((ret = madvise(address, size, MADV_FREE_REUSABLE)) == -1 && (errno == EAGAIN))
		errno = 0;
	return ((ret == -1) && (errno != 0)) ? 1 : 0;
#elif defined(MADV_DONTNEED)
	return madvise(address, size, MADV_DONTNEED) ? 1 : 0;
#elif defined(MADV_FREE)
	return madvise(address, size, MADV_FREE) ? 1 : 0;
#else
	return posix_madvise(address, size, POSIX_MADV_DONTNEED) ? 1 : 0;
#endif
}

#if defined(MADV_FREE_REUSE)
//! Mark a purged range for reuse to count towards the process footprint again. Failures are ignored, the pages are
//  accessible either way
static NOINLINE void
os_mpurge_reuse(void* address, size_t size) {
	while ((madvise(address, size, MADV_FREE_REUSE) == -1) && (errno == EAGAIN))
		errno = 0;
}
#endif

static void
os_munmap(void* address, size_t offset, size_t mapped_size) {
	(void)sizeof(mapped_size);
	address = pointer_offset(address, -(int32_t)offset);
#if ENABLE_UNMAP
#if PLATFORM_WINDOWS
	if (!VirtualFree(address, 0, MEM_RELEASE)) {
		rpmalloc_assert(0, "Failed to unmap virtual memory block");
	}
#else
	if (munmap(address, mapped_size))
		rpmalloc_assert(0, "Failed to unmap virtual memory block");
#endif
#if ENABLE_STATISTICS
	statistics_sub_saturating(&global_statistics.page_mapped, mapped_size / global_config.page_size);
#endif
#endif
}

#if ENABLE_STATISTICS
//! Subtract the committed bytes of a mapping about to be unmapped from the active pages, which count the commits of
//  os_mcommit only. A mapping committing on demand commits after its map, the caller passes the bytes it committed and
//  did not decommit. Without ENABLE_UNMAP the default interface leaves the mapping committed
static void
statistics_unmap_active(const rpmalloc_interface_t* memory_interface, size_t committed_size) {
#if ENABLE_UNMAP
	if (memory_interface->memory_commit == os_mcommit)
		statistics_sub_saturating(&global_statistics.page_active, committed_size / global_config.page_size);
#else
	(void)sizeof(memory_interface);
	(void)sizeof(committed_size);
#endif
}
#endif

//! Map memory with the global memory interface, which must report a mapped size covering the offset and the size
static inline void*
memory_interface_map(size_t size, size_t alignment, size_t* offset, size_t* mapped_size) {
	void* ptr = global_memory_interface->memory_map(size, alignment, offset, mapped_size);
	rpmalloc_assert(!ptr || (*mapped_size >= (*offset + size)), "Memory map did not report the mapped size");
	return ptr;
}

//! Check if a span or huge block mapped with the given interface is mapped reserve-only
static inline int
span_map_reserved(const rpmalloc_interface_t* memory_interface, int commit_on_demand) {
	return os_reserve_only && commit_on_demand && (memory_interface->memory_map == os_mmap);
}

//! Map the address range of a span or huge block, span size aligned, reserve-only if span_map_reserved. A failed map of
//  the default interface is reported unless quiet, for a caller that can do with less, see os_mmap_release
static void*
span_map(const rpmalloc_interface_t* memory_interface, size_t size, size_t* offset, size_t* mapped_size,
         int commit_on_demand, int quiet) {
	if (memory_interface->memory_map == os_mmap)
		return os_mmap_release(size, SPAN_SIZE, offset, mapped_size, !quiet,
		                       span_map_reserved(memory_interface, commit_on_demand));
	void* ptr = memory_interface->memory_map(size, SPAN_SIZE, offset, mapped_size);
	rpmalloc_assert(!ptr || (*mapped_size >= (*offset + size)), "Memory map did not report the mapped size");
	return ptr;
}

//! Memory interface of a span, the global interface unless the span is mapped for a configured heap
static inline const rpmalloc_interface_t*
span_memory_interface(const span_t* span) {
	return span->configured ? span->memory_interface : global_memory_interface;
}

//! Check if the memory interface commits and decommits, without which a span, a huge block or a block of heap
//  structures is used as mapped
static inline int
memory_interface_commit_on_demand(const rpmalloc_interface_t* memory_interface) {
	return os_commit_on_demand() && memory_interface->memory_commit && memory_interface->memory_decommit;
}

//! Set up the memory interface and page name of a fresh span mapping. A span mapped through the global interface
//  holding the default functions records a constant default interface rather than the global copy, which the next
//  initialization overwrites, so a span of a heap configured with only a page name kept across a finalize is unmapped
//  through the default functions that mapped it
static void
span_set_memory_interface(span_t* span, size_t size, const rpmalloc_interface_t* memory_interface,
                          const char* page_name) {
	static const rpmalloc_interface_t os_memory_interface = {os_mmap, os_mcommit, os_mdecommit, os_munmap, 0, 0};
	span->configured = (memory_interface != global_memory_interface) || (page_name != 0);
	if ((memory_interface == global_memory_interface) && (memory_interface->memory_map == os_mmap))
		memory_interface = &os_memory_interface;
	span->memory_interface = memory_interface;
	if (page_name && (memory_interface->memory_map == os_mmap))
		os_set_page_name_to(span, size, page_name);
}

////////////
///
/// Page interface
///
//////

static inline span_t*
page_get_span(page_t* page) {
	return (span_t*)((uintptr_t)page & SPAN_MASK);
}

//! Slot table entry of the slot holding the address, computed from the address alone
static inline page_slot_t*
block_get_slot(const void* block) {
	page_slot_t* slot_table = (page_slot_t*)((uintptr_t)block & SPAN_MASK);
#if defined(__GNUC__) || defined(__clang__)
	// Keep the compiler from merging the span start and the entry offset into one bitwise or, a four
	// instruction sequence the AArch64 machine outliner moves out of the free fast path into a call
	__asm__("" : "+r"(slot_table));
#endif
	return slot_table + (((uintptr_t)block >> SPAN_SLOT_SHIFT) & (SPAN_SLOT_COUNT - 1));
}

static inline page_t*
block_get_page(const void* block) {
	return block_get_slot(block)->page;
}

//! Page structure of the page with the given index, packed in the span metadata
static inline page_t*
span_get_page(span_t* span, uint32_t page_index) {
	return (page_t*)pointer_offset(span, SPAN_PAGE_ARRAY_OFFSET + ((size_t)page_index * PAGE_HEADER_SIZE));
}

//! Index of the first page of a span of pages, the pages before it hold the span metadata
static inline uint32_t
span_first_page(span_t* span) {
	return (span->page_type == PAGE_SMALL) ? SPAN_SMALL_FIRST_PAGE : SPAN_FIRST_PAGE;
}

//! Page structure of a huge block span, which follows the span header
static inline page_t*
span_get_huge_page(span_t* span) {
	return (page_t*)pointer_offset(span, SPAN_HEADER_SIZE);
}

//! Map the slots a huge block can start in to the huge block page, which takes the generic free path
static inline void
span_set_huge_slots(span_t* span) {
	page_t* page = span_get_huge_page(span);
	for (uint32_t islot = 0; islot < SPAN_HEAD_SLOT_COUNT; ++islot) {
		span->slot_head[islot].page = page;
		atomic_store_explicit(&span->slot_head[islot].key, PAGE_KEY_GENERIC, memory_order_relaxed);
	}
}

//! Fast free key of a page owned by the given heap
static inline uintptr_t
page_key(heap_t* heap) {
	return (uintptr_t)heap | 1;
}

//! Fast free key of a page the given heap owns and that takes the fast free path when not full. A page that handed out
//  a realigned block keeps the generic key, so every free into it takes the generic path finding the block start
static inline uintptr_t
page_owner_key(page_t* page, heap_t* heap) {
	return atomic_load_explicit(&page->has_realigned, memory_order_relaxed) ? PAGE_KEY_GENERIC : page_key(heap);
}

//! Start of the memory of a page that is not huge, below the first block by the cache color offset of a medium page.
//  Pages are aligned to at least SMALL_PAGE_SIZE and the offset is below PAGE_COLOR_STEP * PAGE_COLOR_COUNT. Commits,
//  decommits and purges address the page memory from here, its commit size counts from here
static inline void*
page_memory_start(page_t* page) {
	rpmalloc_assert(page->page_type != PAGE_HUGE, "Page memory start of a huge block page");
	return (void*)((uintptr_t)page->block_start & ~(uintptr_t)((PAGE_COLOR_STEP * PAGE_COLOR_COUNT) - 1));
}

//! Set the fast free key in the slot table entries of every slot of the page: one for a small page, 16, 64 and 256
//  for the larger page types
static inline void
page_set_key(page_t* page, uintptr_t key) {
	page_slot_t* slot = block_get_slot(page->block_start);
	if (EXPECTED(page->page_type == PAGE_SMALL)) {
		atomic_store_explicit(&slot->key, key, memory_order_relaxed);
		return;
	}
	uint32_t slot_count = 1U << (2 + (2 * (uint32_t)page->page_type));
	for (uint32_t islot = 0; islot < slot_count; ++islot)
		atomic_store_explicit(&slot[islot].key, key, memory_order_relaxed);
}

static inline size_t
page_get_size(page_t* page) {
	if (page->page_type == PAGE_SMALL)
		return SMALL_PAGE_SIZE;
	else if (page->page_type == PAGE_MEDIUM_SMALL)
		return MEDIUM_SMALL_PAGE_SIZE;
	else if (page->page_type == PAGE_MEDIUM_LARGE)
		return MEDIUM_LARGE_PAGE_SIZE;
	else if (page->page_type == PAGE_LARGE)
		return LARGE_PAGE_SIZE;
	else
		return page_get_span(page)->page_size;
}

#ifndef PAGE_COMMIT_PART_SHIFT
//! A page committing on demand commits its memory as its blocks are initialized, in whole parts, at least doubling
//  the committed size each time. A part is 1/2^PAGE_COMMIT_PART_SHIFT of the page, at least a small page and the
//  commit unit. A page of large blocks most often holds a few of them, committing all of it up front charged the
//  process commit for memory never touched. The doubling bounds the commit calls of a filled page to
//  PAGE_COMMIT_PART_SHIFT + 1
#define PAGE_COMMIT_PART_SHIFT 4
#endif

//! Size of the parts a page commits its memory in, see PAGE_COMMIT_PART_SHIFT
static inline size_t
page_commit_part_size(size_t page_size, uint32_t commit_shift) {
	size_t part = page_size >> PAGE_COMMIT_PART_SHIFT;
	if (part < SMALL_PAGE_SIZE)
		part = SMALL_PAGE_SIZE;
	if (part < ((size_t)1 << commit_shift))
		part = (size_t)1 << commit_shift;
	return (part < page_size) ? part : page_size;
}

#if PAGE_SHARE_DELAY_MS
//! Bytes committed in the pages of thread heaps, shared and orphan pages included, and in the shared free pages,
//  which bound the shared free pages, see page_shared_trim. Changed as pages commit, decommit and are shared
typedef struct page_memory_t {
	atomic_size_t committed;
	atomic_size_t shared;
	//! A cache line of its own, every thread committing, decommitting or sharing a page writes it
	char padding[RPMALLOC_CACHE_LINE_SIZE - 2 * sizeof(atomic_size_t)];
} page_memory_t;
static RPMALLOC_CACHE_ALIGNED page_memory_t global_page_memory;
#endif

static NOINLINE int
heap_retire_unused_page(heap_t* heap, page_type_t page_type, uint32_t size_class, int decommit);

static void
heap_page_free_decommit_head_batch(heap_t* heap, uint32_t page_type, uint32_t count);

#if ENABLE_DECOMMIT
//! Commit the memory of a page committing on demand up to at least the given offset from the page start, in whole
//  parts and at least doubling the committed size. Returns non-zero on failure. The page, in the available list, may
//  have no used block: it counts one across the commit, so a collect from the commit, as by the map fail callback of
//  the default commit, does not retire it under the allocation. A medium-large or large page growing first has the
//  heap give up the memory of a page it keeps unused for another size class, as taking a new page does. A page that
//  gave up its memory this way before does not when it grows again: a program going around the same sizes would
//  otherwise decommit and fault in a page on every round
static NOINLINE int
page_commit_extend(page_t* page, size_t end) {
	size_t page_size = page_get_size(page);
	size_t part = page_commit_part_size(page_size, page->commit_shift);
	size_t commit_size = page->commit_size;
	size_t commit_end = (end + (part - 1)) & ~(part - 1);
	if (commit_end < (commit_size << 1))
		commit_end = commit_size << 1;
	if (commit_end > page_size)
		commit_end = page_size;
	++page->block_used;
	if ((page->page_type >= PAGE_MEDIUM_LARGE) && !page->gave_up_memory &&
	    (heap_decommit_policy(page->heap) != RPMALLOC_DECOMMIT_OFF) &&
	    heap_retire_unused_page(page->heap, (page_type_t)page->page_type, page->size_class, 1)) {
		page_t* retired = page->heap->page_free[page->page_type];
		heap_page_free_decommit_head_batch(page->heap, page->page_type, 1);
		retired->gave_up_memory = retired->is_decommitted;
	}
	int failed = span_memory_interface(page_get_span(page))
	                 ->memory_commit(pointer_offset(page_memory_start(page), commit_size), commit_end - commit_size);
	--page->block_used;
	if (failed)
		return 1;
	_rpmalloc_heap_stat_add(page->heap, committed_size, commit_end - commit_size);
	page->commit_size = (uint32_t)commit_end;
#if PAGE_SHARE_DELAY_MS
	// The pages of first class heaps are not shared, and are unmapped without being decommitted. A thread taking a
	// released first class heap counts its pages whole once they commit more
	if (page->commit_counted || !page->heap->first_class) {
		atomic_fetch_add_explicit(&global_page_memory.committed,
		                          page->commit_counted ? (commit_end - commit_size) : commit_end, memory_order_relaxed);
		page->commit_counted = 1;
	}
#endif
	return 0;
}
#endif

//! Check if a free into the page from the calling thread is local. Comparing the page heap with the thread heap
//  rather than loading heap->owner_thread is one dependent load shorter, the thread heap load does not depend on the
//  page. Frees into the pages of a first class heap with no owner thread are local
static inline int
page_is_thread_heap(page_t* page) {
#if RPMALLOC_FIRST_CLASS_HEAPS
	return ((page->heap == get_thread_heap()) || !page->heap->owner_thread);
#else
	return (page->heap == get_thread_heap());
#endif
}

static inline block_t*
page_block(page_t* page, uint32_t block_index) {
	return pointer_offset(page->block_start, page->block_size * block_index);
}

//! Byte offset of a block from the first block of its page, which fits in 32 bits as a page that is not huge is at
//  most LARGE_PAGE_SIZE (16MiB)
static inline uint32_t
page_block_offset(page_t* page, block_t* block) {
	return (uint32_t)pointer_diff(block, page->block_start);
}

//! Start of the block holding the address, for a pointer of an aligned allocation realigned past its block start
static inline block_t*
page_block_containing(page_t* page, void* ptr) {
	uint32_t block_offset = page_block_offset(page, ptr);
	return pointer_offset(ptr, -(int32_t)(block_offset % page->block_size));
}

//! Set in the thread free token of a full page, whose list is empty
#define THREAD_FREE_FULL (1ULL << 63ULL)
//! Set in the thread free token of a page in the pending page list of its heap or in the orphan list of its size
//  class, cleared when a heap takes the page from the list. A cross-thread free leaving every used block of the page
//  in the list queues the page, which the heap retires when it next needs a page or collects, rather than keeping the
//  memory until it allocates from the page again. A heap does not retire a queued page otherwise
#define THREAD_FREE_QUEUED (1ULL << 62ULL)
//! Mask of the list count in the thread free token
#define THREAD_FREE_COUNT_MASK 0x3FFFFFFFULL

//! The thread free token holds the list head as a byte offset from the first block in the low 32 bits (a block index
//  would cost a division on every cross-thread free and a multiplication on every decode), the list count in the
//  next 30 bits, and the queued and full flags in the top two bits
static inline uint32_t
page_block_from_thread_free_list(page_t* page, uint64_t token, block_t** block) {
	uint32_t block_offset = (uint32_t)(token & 0xFFFFFFFFULL);
	uint32_t list_count = (uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK);
	*block = list_count ? (block_t*)pointer_offset(page->block_start, block_offset) : 0;
	return list_count;
}

static inline uint64_t
page_block_to_thread_free_list(page_t* page, uint32_t block_offset, uint32_t list_count) {
	(void)sizeof(page);
	return ((uint64_t)list_count << 32ULL) | (uint64_t)block_offset;
}

static block_t*
page_get_local_free_block(page_t* page) {
	block_t* block = page->local_free;
	page->local_free = block->next;
	++page->block_used;
	return block;
}

//! Only pages of spans committing on demand can be decommitted, the spans mapped with decommit enabled through a
//  memory interface with commit and decommit functions. The page structure is in the span metadata, so all of the
//  page memory is decommitted and the page must be a whole number of commit units (the page size at span map time)
static inline int
page_can_decommit(page_t* page) {
	return page->commit_on_demand && (page_get_size(page) >= ((size_t)1 << page->commit_shift));
}

//! Mark a page whose committed memory was decommitted. Whether the memory interface may have kept the content is
//  recorded now, while the memory interface of the span is at hand, rather than when the page is reused. The counters
//  of the orphan heap are not updated, it is no thread's heap and the threads decommitting its pages would race on them
static inline void
page_set_decommitted(page_t* page, const rpmalloc_interface_t* memory_interface) {
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
	if (page->heap && (page->heap != &global_heap_orphan))
		_rpmalloc_heap_stat_sub(page->heap, committed_size, page->commit_size);
#endif
#if PAGE_SHARE_DELAY_MS
	if (page->commit_counted) {
		atomic_fetch_sub_explicit(&global_page_memory.committed, page->commit_size, memory_order_relaxed);
		page->commit_counted = 0;
	}
#endif
	page->commit_size = 0;
	page->is_decommitted = 1;
	page->gave_up_memory = 0;
	page->decommit_keeps = (memory_interface->memory_decommit != os_mdecommit);
}

//! Decommit the committed part of the page memory, the rest was never committed
static inline void
page_decommit_memory_pages(page_t* page) {
	if (page->is_decommitted || !page_can_decommit(page))
		return;
	size_t commit_size = page->commit_size;
	const rpmalloc_interface_t* memory_interface = span_memory_interface(page_get_span(page));
	if (commit_size && (memory_interface->memory_decommit(page_memory_start(page), commit_size) != 0))
		return;
	page_set_decommitted(page, memory_interface);
}

//! Make a decommitted page usable again, its memory is committed in parts as its blocks are initialized. Where the
//  OS zero fills decommitted memory the page is flagged zero for zeroed allocations, unless a custom memory interface
//  decommitted it, which may keep the content
static inline void
page_commit_memory_pages(page_t* page) {
	if (!page->is_decommitted)
		return;
	page->is_decommitted = 0;
#if ENABLE_DECOMMIT
#if OS_DECOMMIT_ZEROES
	if (!page->decommit_keeps)
		page->is_zero = 1;
#endif
#endif
}

//! Unlink a page other than the head from the available list, whose head prev pointer is the tail
static inline void
page_available_unlink(heap_t* heap, page_t* page) {
	page->prev->next = page->next;
	if (page->next)
		page->next->prev = page->prev;
	else
		heap->page_available[page->size_class]->prev = page->prev;
}

//! Move the head page of the available list to the tail, the list must hold another page
static inline void
page_available_rotate(heap_t* heap, page_t* page) {
	page_t* tail = page->prev;
	page_t* head = page->next;
	heap->page_available[page->size_class] = head;
	head->prev = page;
	tail->next = page;
	page->prev = tail;
	page->next = 0;
}

static FORCEINLINE void
heap_page_free(heap_t* heap, page_t* page);

//! Retire an available page without used blocks to the free pages of the heap. A queued page is retired when the heap
//  takes it from the pending list instead. The last available page of a size class is kept in place: retiring it
//  would make the next allocation of the class take the generic path and reinitialize the page, which alternating
//  allocations and frees would repeat on every pair. A heap that needs a page for another size class of a medium-large
//  or large page type retires it then, see heap_retire_unused_page
static void
page_available_to_free(page_t* page) {
	rpmalloc_assert(page->is_full == 0, "Page full flag internal failure");
	rpmalloc_assert(page->is_decommitted == 0, "Page decommitted flag internal failure");
	if (UNEXPECTED(atomic_load_explicit(&page->thread_free, memory_order_relaxed) & THREAD_FREE_QUEUED))
		return;
	heap_t* heap = page->heap;
	++heap->activity;
	if (heap->page_available[page->size_class] == page) {
		if (!page->next)
			return;
		heap->page_available[page->size_class] = page->next;
		page->next->prev = page->prev;
	} else {
		page_available_unlink(heap, page);
	}
	heap_page_free(heap, page);
}

//! Put a page without used blocks, unlinked from the available list, in the free pages of the heap. Forced inline,
//  compilers moved it out of the free path once the collect also called it
static FORCEINLINE void
heap_page_free(heap_t* heap, page_t* page) {
	page->is_free = 1;
	page->is_zero = 0;
	page->next = heap->page_free[page->page_type];
	heap->page_free[page->page_type] = page;
	if (!page->next)
		heap->page_free_tail[page->page_type] = page;
	if (++heap->page_free_commit_count[page->page_type] > global_page_free_retain[page->page_type])
		heap_page_free_overflow(heap, page->page_type);
	if (heap_page_free_overflow_other_pending(heap, page->page_type))
		heap_page_free_overflow_other(heap, page->page_type);
}

//! Make a full page available again. Other threads do not modify the token of a page flagged full, which holds only
//  the flags, so a store rather than a CAS clears the full flag
static void
page_full_to_available(page_t* page) {
	rpmalloc_assert(page->is_full == 1, "Page full flag internal failure");
	rpmalloc_assert(page->is_decommitted == 0, "Page decommitted flag internal failure");
	heap_t* heap = page->heap;
	page_t* head = heap->page_available[page->size_class];
	page->next = head;
	page->prev = head ? head->prev : page;
	if (head)
		head->prev = page;
	heap->page_available[page->size_class] = page;
	page->is_full = 0;
	page_set_key(page, page_owner_key(page, heap));
	unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
	atomic_store_explicit(&page->thread_free, token & THREAD_FREE_QUEUED, memory_order_release);
}

static void
page_available_to_full(page_t* page) {
	heap_t* heap = page->heap;
	if (heap->page_available[page->size_class] == page) {
		heap->page_available[page->size_class] = page->next;
		if (page->next)
			page->next->prev = page->prev;
	} else {
		page_available_unlink(heap, page);
	}
	page->is_full = 1;
	page->is_zero = 0;
	page_set_key(page, PAGE_KEY_GENERIC);
}

static inline void
page_put_local_free_block(page_t* page, block_t* block) {
	block->next = page->local_free;
	page->local_free = block;
	_rpmalloc_stat_add_free(page->heap, page->size_class, 1);
	_rpmalloc_heap_stat_blocks(page->heap, page->block_size, -1);
	if (UNEXPECTED(--page->block_used == 0)) {
		page_available_to_free(page);
	} else if (UNEXPECTED(page->is_full != 0)) {
		page_full_to_available(page);
	}
}

//! Put a run of count blocks of the page, linked from first to last, in the page free list at once. Other threads
//  freed them while the page was full, they are counted as freed here, by the thread collecting the heap level thread
//  free list, not by the freeing threads
static void
page_put_thread_free_run(page_t* page, block_t* first, block_t* last, uint32_t count) {
	last->next = page->local_free;
	page->local_free = first;
	page->remote_fed = 1;
	_rpmalloc_stat_add_free(page->heap, page->size_class, count);
	_rpmalloc_heap_stat_blocks(page->heap, page->block_size, -(int32_t)count);
	rpmalloc_assert(count <= page->block_used, "Page block use counter out of sync");
	page->block_used -= count;
	if (page->is_full)
		page_full_to_available(page);
	if (page->block_used == 0)
		page_available_to_free(page);
}

//! Take the thread free list of the page as its local free list, if that is empty. Other threads only replace the
//  list with another valid list, so the loop takes whichever list is there. The queued flag stays until the heap
//  takes the page from the pending list
static NOINLINE void
page_adopt_thread_free_block_list(page_t* page) {
	if (page->local_free)
		return;
	unsigned long long thread_free = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
	if (thread_free & ~THREAD_FREE_QUEUED) {
		test_yield_point();
		while (!atomic_compare_exchange_weak_explicit(&page->thread_free, &thread_free,
		                                              thread_free & THREAD_FREE_QUEUED, memory_order_acquire,
		                                              memory_order_relaxed)) {
		}
		page->remote_fed = 1;
		uint32_t thread_free_count = page_block_from_thread_free_list(page, thread_free, &page->local_free);
		rpmalloc_assert(thread_free_count <= page->block_used, "Page thread free list count internal failure");
		page->block_used -= thread_free_count;
		_rpmalloc_stat_add_free(page->heap, page->size_class, thread_free_count);
		_rpmalloc_heap_stat_blocks(page->heap, page->block_size, -(int32_t)thread_free_count);
	}
}

//! Contended retry path for pushing a block to the heap level thread free list of full pages. Returns the head of the
//  list before the push
static NOINLINE uintptr_t
heap_put_thread_free_block_retry(atomic_uintptr_t* list, block_t* block, uintptr_t prev_head) {
	uint32_t spin = 0;
	do {
		block->next = (void*)prev_head;
		wait_spin(&spin);
	} while (!atomic_compare_exchange_weak_explicit(list, &prev_head, (uintptr_t)block, memory_order_seq_cst,
	                                                memory_order_relaxed));
	return prev_head;
}

//! Outcome of handing a full page of an orphaned heap to the orphan lists, see page_orphan_full: the page is no longer
//  full or no longer a page of the heap, it stays with the orphaned heap, it was handed over with the freed blocks, a
//  thread adopted the heap, or the heap lock was held for too long
#define PAGE_ORPHAN_FULL_LEFT (-1)
#define PAGE_ORPHAN_FULL_KEPT 0
#define PAGE_ORPHAN_FULL_DONE 1
#define PAGE_ORPHAN_FULL_ADOPTED 2
#define PAGE_ORPHAN_FULL_BUSY 3

static int
page_orphan_full(page_t* page, heap_t* heap, block_t* head, block_t** tail_link, uint32_t count);

static NOINLINE void
heap_orphaned_push_flush(heap_t* heap, uint32_t page_type, uintptr_t prev_head);

static NOINLINE void
page_put_thread_free_block(page_t* page, block_t* block);

static NOINLINE void
page_put_thread_free_chain(page_t* page, block_t* head, block_t** tail_link, uint32_t count);

//! Push a block freed into a full page to the heap level thread free list, otherwise the heap would not pick up the
//  block until a thread local free happens. A full page of an orphaned heap is handed to the orphan lists when
//  possible, see page_orphan_full. A page another thread orphaned since the full flag was read is no longer full,
//  and the block goes to its thread free list instead, the orphan heap collects no list. The fence pairs with the
//  owner, which wrote the heap of a page it took from the orphan lists before it flagged the page full. The push and
//  the check after it are sequentially consistent, as are the orphan pass setting the flag and taking the lists after:
//  if the heap was orphaned since the flag was last found unset, the pass or this thread finds the block, which would
//  otherwise wait in the list of a heap no thread uses and keep its page from being emptied. A block page_orphan_full
//  did not take, as the heap lock was held or the page is queued to the heap, is left in the list, and is freed again
//  by heap_orphaned_flush_left
static NOINLINE CODE_ALIGNED void
heap_put_thread_free_block(page_t* page, block_t* block) {
	test_full_free_delay();
	atomic_thread_fence(memory_order_acquire);
	heap_t* heap = page->heap;
	if (UNEXPECTED(heap == &global_heap_orphan)) {
		page_put_thread_free_block(page, block);
		return;
	}
	int was_orphaned = (atomic_load_explicit(&heap->orphaned, memory_order_relaxed) == HEAP_ORPHANED);
	if (UNEXPECTED(was_orphaned)) {
		int orphaned = page_orphan_full(page, heap, block, &block->next, 1);
		if (orphaned == PAGE_ORPHAN_FULL_DONE)
			return;
		if (orphaned == PAGE_ORPHAN_FULL_LEFT) {
			page_put_thread_free_block(page, block);
			return;
		}
		was_orphaned = (orphaned != PAGE_ORPHAN_FULL_ADOPTED);
		test_full_kept_hold(orphaned);
	}
	test_full_push_hold(was_orphaned);
#if ENABLE_LEAK_DETECTION
	atomic_fetch_add_explicit(&heap->thread_free_count, 1, memory_order_relaxed);
#endif
	atomic_uintptr_t* list = &heap->thread_free[page->page_type];
	uintptr_t prev_head = atomic_load_explicit(list, memory_order_relaxed);
	block->next = (void*)prev_head;
	if (UNEXPECTED(!atomic_compare_exchange_weak_explicit(list, &prev_head, (uintptr_t)block, memory_order_seq_cst,
	                                                      memory_order_relaxed)))
		prev_head = heap_put_thread_free_block_retry(list, block, prev_head);
	if (UNEXPECTED(was_orphaned))
		heap_blocks_left_set();
	else if (UNEXPECTED(atomic_load_explicit(&heap->orphaned, memory_order_seq_cst) == HEAP_ORPHANED))
		heap_orphaned_push_flush(heap, (uint32_t)(list - heap->thread_free), prev_head);
}

//! Push a page to the pending page list of its heap. The page has the queued flag set, so it is not retired and
//  stays owned by the heap until the heap takes it from the list. The fence pairs with a heap taking the page from
//  the orphan lists, which wrote the heap before it cleared the queued flag. An orphan pass can have run between the
//  queued flag and the push. It left the page with the heap, whose list no thread takes, and which is then left to
//  heap_orphaned_flush_left. The push and the check are sequentially consistent, as are the pass flagging the heap and
//  looking at the list after, so one of them finds the page
static NOINLINE void
heap_push_pending_page(page_t* page) {
	test_pending_push_delay();
	atomic_thread_fence(memory_order_acquire);
	heap_t* heap = page->heap;
	uintptr_t head = atomic_load_explicit(&heap->page_pending, memory_order_relaxed);
	do {
		page->pending_next = (page_t*)head;
	} while (!atomic_compare_exchange_weak_explicit(&heap->page_pending, &head, (uintptr_t)page, memory_order_seq_cst,
	                                                memory_order_relaxed));
	if (UNEXPECTED(atomic_load_explicit(&heap->orphaned, memory_order_seq_cst) == HEAP_ORPHANED))
		heap_blocks_left_set();
}

//! Thread free token of a push leaving the list with the given head and size, queuing the page when the list then
//  holds every used block of the page. The owner writes the used block count without synchronization, a stale count
//  queues a page the heap does not retire or leaves a page to be adopted from as before
static inline uint64_t
page_thread_free_token(page_t* page, uint64_t prev_thread_free, uint32_t head_offset, uint32_t list_size) {
	uint64_t token =
	    page_block_to_thread_free_list(page, head_offset, list_size) | (prev_thread_free & THREAD_FREE_QUEUED);
	if (list_size == *(volatile uint32_t*)&page->block_used)
		token |= THREAD_FREE_QUEUED;
	return token;
}

//! Contended retry path for pushing a block to the page thread free list, or to the heap level list
//  once the owner has flagged the page full
static NOINLINE void
page_put_thread_free_block_retry(page_t* page, block_t* block, uint32_t block_offset,
                                 unsigned long long prev_thread_free) {
	uint32_t spin = 0;
	uint64_t thread_free;
	do {
		if (prev_thread_free & THREAD_FREE_FULL) {
			heap_put_thread_free_block(page, block);
			return;
		}
		uint32_t list_size = page_block_from_thread_free_list(page, prev_thread_free, &block->next) + 1;
		thread_free = page_thread_free_token(page, prev_thread_free, block_offset, list_size);
		wait_spin(&spin);
	} while (!atomic_compare_exchange_weak_explicit(&page->thread_free, &prev_thread_free, thread_free,
	                                                memory_order_release, memory_order_relaxed));
	if ((thread_free & THREAD_FREE_QUEUED) && !(prev_thread_free & THREAD_FREE_QUEUED))
		heap_push_pending_page(page);
}

//! Push a block to the thread free list of a page owned by another heap, or to the heap level list once the owner
//  has flagged the page full. The uncontended case is a single CAS, the retry loop is out of line so this path needs
//  no stack frame or callee saved registers
static NOINLINE CODE_ALIGNED void
page_put_thread_free_block(page_t* page, block_t* block) {
	unsigned long long prev_thread_free = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
	if (UNEXPECTED(prev_thread_free & THREAD_FREE_FULL)) {
		heap_put_thread_free_block(page, block);
		return;
	}
	uint32_t block_offset = page_block_offset(page, block);
	rpmalloc_assert(!(block_offset % page->block_size), "Block pointer is not aligned to start of block");
	uint32_t list_size = page_block_from_thread_free_list(page, prev_thread_free, &block->next) + 1;
	uint64_t thread_free = page_thread_free_token(page, prev_thread_free, block_offset, list_size);
	test_yield_point();
	if (UNEXPECTED(!atomic_compare_exchange_weak_explicit(&page->thread_free, &prev_thread_free, thread_free,
	                                                      memory_order_release, memory_order_relaxed))) {
		page_put_thread_free_block_retry(page, block, block_offset, prev_thread_free);
		return;
	}
	if (UNEXPECTED((thread_free & THREAD_FREE_QUEUED) && !(prev_thread_free & THREAD_FREE_QUEUED)))
		heap_push_pending_page(page);
}

//! Push a chain of blocks freed into a full page to the heap level thread free list, as heap_put_thread_free_block
//  does for one block. tail_link is the next pointer of the last chained block, which takes the list head
static void
heap_put_thread_free_chain(page_t* page, block_t* head, block_t** tail_link, uint32_t count) {
	test_full_free_delay();
	atomic_thread_fence(memory_order_acquire);
	heap_t* heap = page->heap;
	if (UNEXPECTED(heap == &global_heap_orphan)) {
		page_put_thread_free_chain(page, head, tail_link, count);
		return;
	}
	int was_orphaned = (atomic_load_explicit(&heap->orphaned, memory_order_relaxed) == HEAP_ORPHANED);
	if (UNEXPECTED(was_orphaned)) {
		int orphaned = page_orphan_full(page, heap, head, tail_link, count);
		if (orphaned == PAGE_ORPHAN_FULL_DONE)
			return;
		if (orphaned == PAGE_ORPHAN_FULL_LEFT) {
			page_put_thread_free_chain(page, head, tail_link, count);
			return;
		}
		was_orphaned = (orphaned != PAGE_ORPHAN_FULL_ADOPTED);
		test_full_kept_hold(orphaned);
	}
	test_full_push_hold(was_orphaned);
#if ENABLE_LEAK_DETECTION
	atomic_fetch_add_explicit(&heap->thread_free_count, count, memory_order_relaxed);
#else
	(void)sizeof(count);
#endif
	atomic_uintptr_t* list = &heap->thread_free[page->page_type];
	uintptr_t prev_head = atomic_load_explicit(list, memory_order_relaxed);
	uint32_t spin = 0;
	while (1) {
		*tail_link = (void*)prev_head;
		if (atomic_compare_exchange_weak_explicit(list, &prev_head, (uintptr_t)head, memory_order_seq_cst,
		                                          memory_order_relaxed))
			break;
		wait_spin(&spin);
	}
	if (UNEXPECTED(was_orphaned))
		heap_blocks_left_set();
	else if (UNEXPECTED(atomic_load_explicit(&heap->orphaned, memory_order_seq_cst) == HEAP_ORPHANED))
		heap_orphaned_push_flush(heap, (uint32_t)(list - heap->thread_free), prev_head);
}

//! Push a chain of count blocks into a page owned by another heap with one CAS, to the page thread free list or to
//  the heap level list once the owner has flagged the page full. tail_link is the next pointer of the last chained
//  block, which takes the list head
static NOINLINE CODE_ALIGNED void
page_put_thread_free_chain(page_t* page, block_t* head, block_t** tail_link, uint32_t count) {
	unsigned long long prev_thread_free = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
	uint32_t head_offset = page_block_offset(page, head);
	uint32_t spin = 0;
	while (1) {
		if (prev_thread_free & THREAD_FREE_FULL) {
			heap_put_thread_free_chain(page, head, tail_link, count);
			return;
		}
		uint32_t list_size = page_block_from_thread_free_list(page, prev_thread_free, tail_link) + count;
		uint64_t thread_free = page_thread_free_token(page, prev_thread_free, head_offset, list_size);
		test_yield_point();
		if (atomic_compare_exchange_weak_explicit(&page->thread_free, &prev_thread_free, thread_free,
		                                          memory_order_release, memory_order_relaxed)) {
			if ((thread_free & THREAD_FREE_QUEUED) && !(prev_thread_free & THREAD_FREE_QUEUED))
				heap_push_pending_page(page);
			return;
		}
		wait_spin(&spin);
	}
}

//! Push the calling thread's free chain to its page. The chain page is kept, a following free into it begins a new
//  chain
static NOINLINE CODE_ALIGNED void
thread_free_chain_flush(thread_context_t* thread) {
	uint32_t count = thread->chain_count;
	if (!count)
		return;
	block_t** tail_link = thread->chain_link;
	thread->chain_count = 0;
	thread->chain_link = &thread->chain_head;
	page_put_thread_free_chain(thread->chain_page, thread->chain_head, tail_link, count);
}

//! Flush the calling thread's free chain and stop batching, for a thread leaving its heap
static void
thread_free_chain_release(void) {
	thread_context_t* thread = &global_thread;
	thread_free_chain_flush(thread);
	thread->chain_page = 0;
}

#if defined(__APPLE__)
//! Thread local variable destructor pushing the free chain of an exiting thread. Runs while thread local storage is
//  still valid, unlike the thread exit destructor
static void
thread_free_chain_exit(void* context) {
	thread_context_t* thread = context;
	thread_free_chain_flush(thread);
	thread->chain_page = 0;
	thread->chain_exit = CHAIN_EXIT_FINALIZED;
}
#endif

//! Make sure the calling thread's chain is pushed when the thread exits, returns non-zero if it is and the thread can
//  batch. The thread exit destructor finalizes a thread with a heap, which pushes the chain, and only runs for a
//  thread with a heap. Threads that only free (consumers) are common and have no heap, so such a thread registers
//  the destructor with the fallback heap as value, the value a finalized thread leaves. A finalized thread stops
//  batching until it has a heap again, the destructor may not run another time. On macOS thread local storage is
//  reinitialized before the thread exit destructor runs, which then sees an empty chain, so every batching thread
//  registers a thread local variable destructor instead. Once the module is unloaded the destructor is released and
//  the thread does not batch
static NOINLINE int
thread_free_chain_register(thread_context_t* thread) {
	if (thread->chain_exit == CHAIN_EXIT_UNREGISTERED) {
#if defined(__APPLE__)
		_tlv_atexit(thread_free_chain_exit, thread);
#elif PLATFORM_WINDOWS
		if (fls_key == FLS_OUT_OF_INDEXES)
			return 0;
		FlsSetValue(fls_key, &global_heap_fallback);
#else
		if (!pthread_key_created)
			return 0;
		pthread_setspecific(pthread_key, &global_heap_fallback);
#endif
		thread->chain_exit = CHAIN_EXIT_REGISTERED;
	}
	return (thread->chain_exit == CHAIN_EXIT_REGISTERED);
}

//! Begin a chain with the second free in a row into the chain page, the first was pushed at once so a lone free is
//  never delayed. Only small and medium small pages are batched, bounding the memory a thread holds back, and not
//  pages of first class heaps. A thread with its heap idle does not batch, it has no flush points until it takes the
//  heap back and would hold the blocks back from the reaps
static NOINLINE void
thread_free_chain_begin(page_t* page, block_t* block) {
	thread_context_t* thread = &global_thread;
	int batch = (page->page_type <= PAGE_MEDIUM_SMALL) && !thread->idle_heap;
#if RPMALLOC_FIRST_CLASS_HEAPS
	batch = batch && !page->heap_first_class;
#endif
	if (batch) {
#if defined(__APPLE__)
		int exit_push = (thread->chain_exit == CHAIN_EXIT_REGISTERED);
#else
		int exit_push = thread->heap->id || (thread->chain_exit == CHAIN_EXIT_REGISTERED);
#endif
		if (UNEXPECTED(!exit_push))
			batch = thread_free_chain_register(thread);
	}
	if (!batch) {
		thread->chain_page = 0;
		page_put_thread_free_block(page, block);
		return;
	}
	rpmalloc_assert(!(page_block_offset(page, block) % page->block_size),
	                "Block pointer is not aligned to start of block");
	thread->chain_head = block;
	thread->chain_link = &block->next;
	thread->chain_count = 1;
#if THREAD_FREE_CHAIN_LIMIT_BYTES
	if (UNEXPECTED(page->block_size >= THREAD_FREE_CHAIN_LIMIT_BYTES))
		thread_free_chain_flush(thread);
#endif
}

//! A cross-thread free into another page than the chain page ending a run of chained frees
static NOINLINE void
thread_free_chain_switch_flush(page_t* page, block_t* block) {
	thread_context_t* thread = &global_thread;
	thread_free_chain_flush(thread);
	thread->chain_page = page;
	page_put_thread_free_block(page, block);
}

//! Hand the page local free list to the heap as the free list of its size class. Every initialized block not counted
//  as used is in the local free list, so all initialized blocks then count as used
static void
page_push_local_free_to_heap(page_t* page) {
	++page->heap->activity;
	page->heap->local_free[page->size_class] = page->local_free;
	page->block_used = page->block_initialized;
	page->local_free = 0;
	// The list can begin with the block it did when the page was last found in use, and hold more blocks
	page->in_use_head = 0;
}

//! Initialize the next block of the page, returns null if committing its memory failed. A small page of blocks below
//  half the memory page size (global_config.page_size) also links the following blocks starting in the same memory
//  page into its local free list. Blocks are initialized in address order with the committed part of the page ahead
//  of them, and a small page commits all of its memory with its first block, so the blocks it links are committed
static NOINLINE CODE_ALIGNED void*
page_initialize_blocks(page_t* page) {
	rpmalloc_assert(page->block_initialized < page->block_count, "Block initialization internal failure");
#if ENABLE_DECOMMIT
	size_t block_end = (size_t)pointer_diff(page_block(page, page->block_initialized + 1), page_memory_start(page));
	if (UNEXPECTED(block_end > page->commit_size) && (page_commit_extend(page, block_end) != 0))
		return 0;
#endif
	block_t* block = page_block(page, page->block_initialized);
	++page->block_initialized;
	++page->block_used;

	if ((page->page_type == PAGE_SMALL) && (page->block_size < (global_config.page_size >> 1))) {
		void* memory_page_start = (void*)((uintptr_t)block & ~(uintptr_t)(global_config.page_size - 1));
		void* memory_page_next = pointer_offset(memory_page_start, global_config.page_size);
		block_t* free_block = pointer_offset(block, page->block_size);
		block_t* first_block = free_block;
		block_t* last_block = free_block;
		uint32_t list_count = 0;
		uint32_t max_list_count = page->block_count - page->block_initialized;
		while (((void*)free_block < memory_page_next) && (list_count < max_list_count)) {
			last_block = free_block;
			free_block->next = pointer_offset(free_block, page->block_size);
			free_block = free_block->next;
			++list_count;
		}
		if (list_count) {
			last_block->next = 0;
			page->local_free = first_block;
			page->block_initialized += list_count;
		}
	}

	return block;
}

//! Allocate a block from the page and zero its first zero_size bytes. Returns null if the page has no free block
//  left, the caller then rotates it or marks it full, or if committing the block memory failed. A page whose free
//  list moved to the heap free list is still in use and is not marked full, which would make the next local free
//  into it take the generic path to make it available again. A refill taking blocks from the page local free list
//  sets local_reuse: fresh blocks only stay there across refills when the heap free list was not empty at the refill
//  or was handed back to the page, otherwise the blocks were freed into the page
static inline RPMALLOC_ALLOCATOR void*
page_allocate_block(page_t* page, size_t zero_size) {
	unsigned int is_zero = 0;
	block_t* block = 0;
	if (page->local_free != 0) {
		page->local_reuse = 1;
		block = page_get_local_free_block(page);
	}
	if (UNEXPECTED(block == 0)) {
		if (atomic_load_explicit(&page->thread_free, memory_order_acquire) != 0) {
			page_adopt_thread_free_block_list(page);
			block = (page->local_free != 0) ? page_get_local_free_block(page) : 0;
		}
		if (block == 0) {
			if (page->block_initialized == page->block_count) {
				rpmalloc_assert(page->block_used == page->block_count, "Page block use counter out of sync");
				rpmalloc_assert(!page->is_full, "Page block use counter out of sync with full flag");
				return 0;
			}
			block = page_initialize_blocks(page);
#if ENABLE_DECOMMIT
			if (UNEXPECTED(block == 0))
				return 0;
#endif
			is_zero = page->is_zero;
		}
	}

	rpmalloc_assert(page->block_used <= page->block_count, "Page block use counter out of sync");
	if (page->local_free && !page->heap->local_free[page->size_class])
		page_push_local_free_to_heap(page);

	if (zero_size) {
		if (!is_zero)
			memset(block, 0, zero_size);
		else
			*(uintptr_t*)block = 0;
	}

	return block;
}

////////////
///
/// Span interface
///
//////

static inline int
span_is_thread_heap(span_t* span) {
#if RPMALLOC_FIRST_CLASS_HEAPS
	return ((span->heap == get_thread_heap()) || !span->heap->owner_thread);
#else
	return (span->heap == get_thread_heap());
#endif
}

#if ENABLE_DECOMMIT
//! Commit the span metadata from the committed part up to the given offset, out of line from the page paths
static NOINLINE int
span_commit_metadata_extend(span_t* span, size_t metadata_end) {
	size_t commit_end = (metadata_end + (SPAN_METADATA_COMMIT_CHUNK - 1)) & ~(size_t)(SPAN_METADATA_COMMIT_CHUNK - 1);
	size_t commit_size = commit_end - span->metadata_commit;
	if (span_memory_interface(span)->memory_commit(pointer_offset(span, span->metadata_commit), commit_size) != 0)
		return 1;
	_rpmalloc_heap_stat_add(span->heap, committed_size, commit_size);
	span->metadata_commit = (uint32_t)commit_end;
	return 0;
}

//! Commit the span metadata up to the given offset, for spans committing on demand
static inline int
span_commit_metadata(span_t* span, size_t metadata_end) {
	if (metadata_end <= span->metadata_commit)
		return 0;
	return span_commit_metadata_extend(span, metadata_end);
}
#endif

//! Initialize the next page of the partial span of its heap, moving the span to the full list once all its pages
//  are initialized. A reserve-only span commits the page structure here and the page memory as its blocks are
//  initialized, other spans are committed whole when mapped. Returns 0 if the page structure cannot be committed
static inline page_t*
span_allocate_page(span_t* span) {
	rpmalloc_assert(span->page_initialized < span->page_count, "Page initialization internal failure");
	heap_t* heap = span->heap;
	uint32_t page_index = span->page_initialized;
	page_t* page = span_get_page(span, page_index);
	void* page_memory = pointer_offset(span, (size_t)span->page_size * page_index);
	if (UNEXPECTED(page_index == global_thp_small_page) && (span->page_type == PAGE_SMALL))
		thp_advise_small_span(span);

#if ENABLE_DECOMMIT
	if (span->commit_on_demand &&
	    (span_commit_metadata(span, (size_t)pointer_diff(page, span) + PAGE_HEADER_SIZE) != 0))
		return 0;
#endif
	page->commit_size = span->commit_on_demand ? 0 : span->page_size;
	++span->page_initialized;

	page->page_type = (uint16_t)span->page_type;
	page->commit_on_demand = span->commit_on_demand;
	page->commit_shift = span->commit_shift;
	page->is_zero = 1;
	page->is_decommitted = 0;
	page->heap = heap;
	page->block_start = page_memory;
	rpmalloc_assert(page_is_thread_heap(page), "Page owner thread mismatch");

	size_t slot_count = (size_t)span->page_size >> SPAN_SLOT_SHIFT;
	page_slot_t* slot = block_get_slot(page_memory);
	for (size_t islot = 0; islot < slot_count; ++islot)
		slot[islot].page = page;

	if (span->page_initialized == span->page_count) {
		rpmalloc_assert(span == heap->span_partial[span->page_type], "Span partial tracking out of sync");
		heap->span_partial[span->page_type] = 0;

		span->next = heap->span_full;
		heap->span_full = span;
	}

	return page;
}

//! Cache of freed huge block mappings, saving the munmap, mmap and page faults of each huge allocation cycle.
//! Cached plus live huge bytes stay within a budget of the peak requested bytes of live huge blocks over the current
//! and the previous epoch plus a headroom of HUGE_CACHE_HEADROOM_PERCENT of it, at least HUGE_CACHE_HEADROOM_MIN
//! bytes, and cached bytes alone within HUGE_CACHE_CACHED_LIMIT. Mappings idle for an epoch are unmapped, then the
//! least recently freed ones while over either bound, trimming instead the first that can decommit and holds more
//! than the excess. Besides the huge block paths, the page refill, page free overflow, thread exit and collect paths
//! unmap idle mappings, so a program that keeps allocating releases them without another huge block call. A mapping
//! that can decommit is reused for a request within its address range and of at least two fifths of its committed size,
//! committed up to the committed end of the request, see span_huge_commit_end, and keeping slack up to the committed
//! end of twice the request within the budget, the tail beyond decommitted. In a huge block span the page count is the
//! committed pages, the page request the usable size and the mapped size less the offset the address range
#ifndef HUGE_CACHE_SLOT_COUNT
#define HUGE_CACHE_SLOT_COUNT 32
#endif
#ifndef HUGE_CACHE_HEADROOM_PERCENT
#define HUGE_CACHE_HEADROOM_PERCENT 20
#endif
#ifndef HUGE_CACHE_HEADROOM_MIN
#define HUGE_CACHE_HEADROOM_MIN (64 * 1024 * 1024)
#endif
//! Largest number of committed bytes the cache holds, bounding what a burst of large blocks leaves cached
#ifndef HUGE_CACHE_CACHED_LIMIT
#define HUGE_CACHE_CACHED_LIMIT (1024 * 1024 * 1024)
#endif
#ifndef HUGE_CACHE_EPOCH_MS
#define HUGE_CACHE_EPOCH_MS 1000
#endif

//! Committed bytes of a huge block mapping
static inline size_t
span_huge_committed(span_t* span) {
	return (size_t)span->page_count * span->page_size;
}

//! Committed end of a huge block mapping for a block of the given rounded size. A mapping of the OS interface in
//  transparent huge page mode is advised for huge pages over its whole address range, so the fault of the last partial
//  huge page of the block fills the whole huge page where the range holds it, and the committed end is the end of that
//  huge page: the committed size then counts all the block can make resident, and a decommit from it never splits a
//  huge page. In reserve only mode a decommitted tail stays accessible, so a tail never committed is committed up to
//  the end of the huge page as well. Mappings of other memory interfaces are not advised and keep the rounded size
static size_t
span_huge_commit_end(const span_t* span, size_t alloc_size) {
	size_t range = (size_t)span->mapped_size - span->offset;
	if (!span->huge_thp || (span->memory_interface->memory_map != os_mmap) || (alloc_size >= range))
		return alloc_size;
	size_t huge_end = (alloc_size + (os_thp_size - 1)) & ~(os_thp_size - 1);
	return (huge_end <= range) ? huge_end : alloc_size;
}

#if ENABLE_STATISTICS
//! Subtract the bytes a span committing on demand committed from the active pages before it is unmapped: the
//  committed size of a huge block, or the metadata and the committed part of each initialized page of a span of
//  pages, none of a decommitted page. Other spans are committed whole when mapped, which is not counted. Kept out of
//  line, each caller unmaps right after and inlining would only grow its cold unmap path
static NOINLINE void
statistics_span_unmap(span_t* span) {
	if (!span->commit_on_demand)
		return;
	size_t committed_size;
	if (span->page_type == PAGE_HUGE) {
		committed_size = span_huge_committed(span);
	} else {
		committed_size = span->metadata_commit;
		for (uint32_t ipage = span_first_page(span); ipage < span->page_initialized; ++ipage)
			committed_size += span_get_page(span, ipage)->commit_size;
	}
	statistics_unmap_active(span_memory_interface(span), committed_size);
}
#endif

#if ENABLE_STATISTICS
static void
statistics_add_huge_alloc(size_t size) {
	size_t huge_alloc_current =
	    atomic_fetch_add_explicit(&global_statistics.huge_alloc, size, memory_order_relaxed) + size;
	size_t huge_alloc_peak = atomic_load_explicit(&global_statistics.huge_alloc_peak, memory_order_relaxed);
	while (huge_alloc_current > huge_alloc_peak) {
		if (atomic_compare_exchange_weak_explicit(&global_statistics.huge_alloc_peak, &huge_alloc_peak,
		                                          huge_alloc_current, memory_order_relaxed, memory_order_relaxed))
			break;
	}
}
#endif

#if HUGE_CACHE_SLOT_COUNT

//! A cached mapping, with what the lookup compares kept in the slot instead of the span header
typedef struct huge_cache_slot_t {
	span_t* span;
	//! Committed bytes of the mapping
	size_t committed;
	//! Address range the mapping can commit
	size_t range;
	//! Time the mapping was freed
	uint64_t free_ms;
	//! Nonzero if the mapping can commit and decommit its tail
	uint32_t decommit;
	//! Transparent huge page advice of the mapping (HUGE_ADVICE_*), only reused for requests with the same advice
	uint32_t advice;
} huge_cache_slot_t;

typedef struct huge_cache_t {
	//! Spin lock guarding every field but idle_ms
	atomic_uintptr_t lock;
	//! Committed bytes of cached mappings
	size_t cached;
	//! Committed bytes of live huge blocks, including slack kept from reused mappings
	size_t live;
	//! Requested bytes of live huge blocks
	size_t live_request;
	//! Peak of the requested bytes of live huge blocks in the current [0] and the previous [1] epoch
	size_t peak[2];
	//! Start of the current epoch
	uint64_t epoch_ms;
	//! Time the least recently freed mapping turns idle, an epoch after it was freed, zero when the cache is empty.
	//! Read without the lock to skip the collect
	atomic_ullong idle_ms;
	uint32_t count;
	//! Threads unmapping or trimming mappings they took out of the cache, or changing what is committed of one to reuse
	//  it, which is unmapped if a commit fails. Raised with the lock held
	atomic_uint unmapping;
	//! Cached mappings, least recently freed first
	huge_cache_slot_t slot[HUGE_CACHE_SLOT_COUNT];
} huge_cache_t;

static huge_cache_t global_huge_cache;

//! A mapping taken out of the cache to be trimmed to committed bytes outside the lock
typedef struct huge_cache_trim_t {
	span_t* span;
	size_t committed;
	uint64_t free_ms;
} huge_cache_trim_t;

static inline void
huge_cache_lock_acquire(void) {
	uintptr_t lock = 0;
	uint32_t spin = 0;
	while (!atomic_compare_exchange_weak_explicit(&global_huge_cache.lock, &lock, 1, memory_order_acquire,
	                                              memory_order_relaxed)) {
		lock = 0;
		wait_spin(&spin);
	}
}

static inline void
huge_cache_lock_release(void) {
	atomic_store_explicit(&global_huge_cache.lock, 0, memory_order_release);
}

static inline size_t
huge_cache_sub(size_t value, size_t sub) {
	return (value > sub) ? (value - sub) : 0;
}

//! Start a new epoch once the current one has passed, keeping its peak as the previous one, or the live request if
//! a whole epoch passed without a call, then raise the current peak to the live request (lock held)
static void
huge_cache_epoch(uint64_t now) {
	if (now >= (global_huge_cache.epoch_ms + HUGE_CACHE_EPOCH_MS)) {
		int previous_ended = (now >= (global_huge_cache.epoch_ms + (2 * HUGE_CACHE_EPOCH_MS)));
		global_huge_cache.peak[1] = previous_ended ? global_huge_cache.live_request : global_huge_cache.peak[0];
		global_huge_cache.peak[0] = global_huge_cache.live_request;
		global_huge_cache.epoch_ms = now;
	}
	if (global_huge_cache.live_request > global_huge_cache.peak[0])
		global_huge_cache.peak[0] = global_huge_cache.live_request;
}

//! Bytes that cached and live huge blocks may use (lock held)
static inline size_t
huge_cache_budget(void) {
	size_t peak = global_huge_cache.peak[0];
	if (global_huge_cache.peak[1] > peak)
		peak = global_huge_cache.peak[1];
	size_t headroom = (peak / 100) * HUGE_CACHE_HEADROOM_PERCENT;
	if (headroom < (size_t)HUGE_CACHE_HEADROOM_MIN)
		headroom = (size_t)HUGE_CACHE_HEADROOM_MIN;
	return peak + headroom;
}

//! Fill a cache slot with a mapping (lock held)
static void
huge_cache_slot_set(huge_cache_slot_t* slot, span_t* span, size_t committed, uint64_t free_ms) {
	slot->span = span;
	slot->committed = committed;
	slot->range = (size_t)span->mapped_size - span->offset;
	slot->free_ms = free_ms;
	slot->decommit = span->commit_on_demand;
	slot->advice = span->huge_thp ? HUGE_ADVICE_THP : (span->huge_nohuge ? HUGE_ADVICE_NOHUGE : 0);
}

//! Remove the slot from the cache, keeping the order of the others (lock held)
static void
huge_cache_remove(uint32_t islot) {
	huge_cache_slot_t* slot = global_huge_cache.slot;
	global_huge_cache.cached -= slot[islot].committed;
	--global_huge_cache.count;
	memmove(slot + islot, slot + islot + 1, (global_huge_cache.count - islot) * sizeof(huge_cache_slot_t));
}

//! Remove the mappings idle for an epoch, then the least recently freed ones while live plus cached plus extra bytes
//! are over the budget or cached plus extra bytes over HUGE_CACHE_CACHED_LIMIT; slot order makes both the first
//! ones. Removed mappings are chained to purge through the span next pointer, to be unmapped outside the lock. The
//! first non-idle one that can decommit and holds more than the excess plus a page, a huge page in transparent huge
//! page mode, is instead taken out in trim, to be cut by the excess down to such a boundary outside the lock:
//! unmapping it whole would leave that much budget unused and a later reuse would fault the pages in again
//! (lock held)
static span_t*
huge_cache_evict(uint64_t now, size_t extra, size_t budget, span_t* purge, huge_cache_trim_t* trim) {
	huge_cache_slot_t* slot = global_huge_cache.slot;
	uint32_t count = global_huge_cache.count;
	uint32_t evict = 0;
	while (evict < count) {
		size_t used = global_huge_cache.live + global_huge_cache.cached + extra;
		size_t cached = global_huge_cache.cached + extra;
		int idle = (now >= (slot[evict].free_ms + HUGE_CACHE_EPOCH_MS));
		if (!idle && (used <= budget) && (cached <= (size_t)HUGE_CACHE_CACHED_LIMIT))
			break;
		global_huge_cache.cached -= slot[evict].committed;
		if (!idle && !trim->span && slot[evict].decommit) {
			size_t over = (used > budget) ? (used - budget) : 0;
			if ((cached > (size_t)HUGE_CACHE_CACHED_LIMIT) && ((cached - (size_t)HUGE_CACHE_CACHED_LIMIT) > over))
				over = cached - (size_t)HUGE_CACHE_CACHED_LIMIT;
			size_t granularity = (slot[evict].advice & HUGE_ADVICE_THP) ? os_thp_size : slot[evict].span->page_size;
			size_t committed = slot[evict].committed;
			if (committed > (over + granularity)) {
				size_t keep = committed - over;
				trim->span = slot[evict].span;
				trim->committed = keep - (keep % granularity);
				trim->free_ms = slot[evict].free_ms;
				++evict;
				break;
			}
		}
		slot[evict].span->next = purge;
		purge = slot[evict].span;
		++evict;
	}
	if (evict) {
		count -= evict;
		memmove(slot, slot + evict, count * sizeof(huge_cache_slot_t));
		global_huge_cache.count = count;
	}
	uint64_t idle_ms = count ? (slot[0].free_ms + HUGE_CACHE_EPOCH_MS) : 0;
	atomic_store_explicit(&global_huge_cache.idle_ms, idle_ms, memory_order_relaxed);
	return purge;
}

static void
huge_cache_unmap(span_t* purge) {
	while (purge) {
		span_t* next = purge->next;
#if ENABLE_STATISTICS
		statistics_span_unmap(purge);
#endif
		global_memory_interface->memory_unmap(purge, purge->offset, purge->mapped_size);
		purge = next;
	}
}

//! Decommit the tail of a mapping taken out to be trimmed and cache it again at its place in free time order if it
//! still fits the bounds, otherwise, or if the decommit fails, unmap it
static void
huge_cache_trim(huge_cache_trim_t* trim) {
	span_t* span = trim->span;
	if (!span)
		return;
	size_t committed = span_huge_committed(span);
	if (global_memory_interface->memory_decommit(pointer_offset(span, trim->committed), committed - trim->committed)) {
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		global_memory_interface->memory_unmap(span, span->offset, span->mapped_size);
		return;
	}
	span->page_count = (uint32_t)(trim->committed / span->page_size);
	committed = trim->committed;
	int cached = 0;
	huge_cache_lock_acquire();
	uint32_t count = global_huge_cache.count;
	if ((count < HUGE_CACHE_SLOT_COUNT) &&
	    ((global_huge_cache.live + global_huge_cache.cached + committed) <= huge_cache_budget()) &&
	    ((global_huge_cache.cached + committed) <= (size_t)HUGE_CACHE_CACHED_LIMIT)) {
		huge_cache_slot_t* slot = global_huge_cache.slot;
		uint32_t islot = count;
		while (islot && (slot[islot - 1].free_ms > trim->free_ms))
			--islot;
		memmove(slot + islot + 1, slot + islot, (count - islot) * sizeof(huge_cache_slot_t));
		huge_cache_slot_set(slot + islot, span, committed, trim->free_ms);
		global_huge_cache.count = count + 1;
		global_huge_cache.cached += committed;
		atomic_store_explicit(&global_huge_cache.idle_ms, slot[0].free_ms + HUGE_CACHE_EPOCH_MS, memory_order_relaxed);
		cached = 1;
	}
	huge_cache_lock_release();
	if (!cached) {
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		global_memory_interface->memory_unmap(span, span->offset, span->mapped_size);
	}
}

//! Release the lock, then unmap the mappings taken out of the cache and trim one. The threads doing so are counted for
//  a thread out of memory to wait for them, see huge_cache_release. Returns the number of other threads doing so when
//  the lock was released
static uint32_t
huge_cache_unlock_unmap(span_t* purge, huge_cache_trim_t* trim) {
	int unmapping = purge || trim->span;
	uint32_t others = atomic_load_explicit(&global_huge_cache.unmapping, memory_order_acquire);
	if (unmapping)
		atomic_fetch_add_explicit(&global_huge_cache.unmapping, 1, memory_order_relaxed);
	huge_cache_lock_release();
	if (!unmapping)
		return others;
	test_huge_unmap_delay();
	huge_cache_unmap(purge);
	huge_cache_trim(trim);
	memory_release_end(&global_huge_cache.unmapping);
	return others;
}

//! Add committed and requested bytes to the live huge blocks, evicting cached mappings over the budget
static void
huge_cache_live_add(size_t committed, size_t request) {
	uint64_t now = monotonic_time_ms();
	huge_cache_lock_acquire();
	global_huge_cache.live += committed;
	global_huge_cache.live_request += request;
	huge_cache_epoch(now);
	huge_cache_trim_t trim = {0};
	span_t* purge = huge_cache_evict(now, 0, huge_cache_budget(), 0, &trim);
	huge_cache_unlock_unmap(purge, &trim);
}

static void
huge_cache_live_sub(size_t committed, size_t request) {
	huge_cache_lock_acquire();
	global_huge_cache.live = huge_cache_sub(global_huge_cache.live, committed);
	global_huge_cache.live_request = huge_cache_sub(global_huge_cache.live_request, request);
	huge_cache_lock_release();
}

//! Once the least recently freed mapping is idle, unmap the idle mappings and the ones over the decayed budget.
//! Called from other paths than the huge block paths, so a program that stops using huge blocks does not keep the
//! cache
static NOINLINE void
huge_cache_collect(uint64_t now) {
	uint64_t idle_ms = (uint64_t)atomic_load_explicit(&global_huge_cache.idle_ms, memory_order_relaxed);
	if (!idle_ms || (now < idle_ms))
		return;
	huge_cache_lock_acquire();
	huge_cache_epoch(now);
	huge_cache_trim_t trim = {0};
	span_t* purge = huge_cache_evict(now, 0, huge_cache_budget(), 0, &trim);
	huge_cache_unlock_unmap(purge, &trim);
}

//! Collect from the page refill path, reading the clock only while the cache holds mappings: an empty cache costs
//! one relaxed load
static inline void
huge_cache_collect_idle(void) {
	if (atomic_load_explicit(&global_huge_cache.idle_ms, memory_order_relaxed))
		huge_cache_collect(monotonic_time_ms());
}

//! Take every mapping out of the cache, chained for huge_cache_unmap, and restart the demand peaks from the live
//! request (lock held)
static span_t*
huge_cache_take_all(void) {
	span_t* purge = 0;
	for (uint32_t islot = 0; islot < global_huge_cache.count; ++islot) {
		global_huge_cache.slot[islot].span->next = purge;
		purge = global_huge_cache.slot[islot].span;
	}
	global_huge_cache.count = 0;
	global_huge_cache.cached = 0;
	atomic_store_explicit(&global_huge_cache.idle_ms, 0, memory_order_relaxed);
	global_huge_cache.peak[0] = global_huge_cache.live_request;
	global_huge_cache.peak[1] = global_huge_cache.live_request;
	global_huge_cache.epoch_ms = 0;
	return purge;
}

//! Unmap every cached mapping, for trim and finalization
static uint32_t
huge_cache_flush(void) {
	huge_cache_lock_acquire();
	huge_cache_trim_t trim = {0};
	return huge_cache_unlock_unmap(huge_cache_take_all(), &trim);
}

//! Remove a freed huge block from the live blocks and cache its mapping if it fits the bounds, returns nonzero if
//! cached. The epoch advances first, the block was live up to now and counts in the peak even after epochs without
//! huge block calls. A mapping from before a reinitialization with another page size, or too large for the cached
//! limit or the budget left by the live blocks, is not cached and makes no room by evicting other mappings. With
//! every slot in use the least recently freed mapping is replaced. The clock is read before the lock, so the free
//! time is raised to the last slot's to keep the slots ordered
static int
huge_cache_push(span_t* span) {
	size_t committed = span_huge_committed(span);
	int cached = 0;
	uint64_t now = monotonic_time_ms();
	huge_cache_lock_acquire();
	huge_cache_epoch(now);
	global_huge_cache.live = huge_cache_sub(global_huge_cache.live, committed);
	global_huge_cache.live_request =
	    huge_cache_sub(global_huge_cache.live_request, (size_t)span->page_request * span->page_size);
	int cacheable = (span->page_size == global_config.page_size) && (committed <= (size_t)HUGE_CACHE_CACHED_LIMIT) &&
	                ((global_huge_cache.live + committed) <= huge_cache_budget());
	huge_cache_trim_t trim = {0};
	span_t* purge = huge_cache_evict(now, cacheable ? committed : 0, huge_cache_budget(), 0, &trim);
	if (cacheable && ((global_huge_cache.live + global_huge_cache.cached + committed) <= huge_cache_budget()) &&
	    ((global_huge_cache.cached + committed) <= (size_t)HUGE_CACHE_CACHED_LIMIT)) {
		huge_cache_slot_t* slot = global_huge_cache.slot;
		if (global_huge_cache.count == HUGE_CACHE_SLOT_COUNT) {
			slot[0].span->next = purge;
			purge = slot[0].span;
			huge_cache_remove(0);
		}
		uint32_t count = global_huge_cache.count;
		uint64_t free_ms = now;
		if (count && (slot[count - 1].free_ms > free_ms))
			free_ms = slot[count - 1].free_ms;
		huge_cache_slot_set(slot + count, span, committed, free_ms);
		global_huge_cache.count = count + 1;
		global_huge_cache.cached += committed;
		atomic_store_explicit(&global_huge_cache.idle_ms, slot[0].free_ms + HUGE_CACHE_EPOCH_MS, memory_order_relaxed);
		cached = 1;
	}
	huge_cache_unlock_unmap(purge, &trim);
	return cached;
}

//! Count a huge block request of the given page aligned size as live and take the cached mapping that fits it best,
//! returns 0 on a miss. commit_size receives the committed size the block is accounted with, the request size on a
//! miss. Only mappings with the transparent huge page sizing and advice of the request fit. A mapping that can
//! decommit fits a request within its address range and of at least two fifths of its committed size: reusing a
//! larger one decommits more than half the request beyond twice the request, pages a larger request would reuse, and
//! with a cache full of large mappings smaller requests decommitted pages that larger ones then faulted in again.
//! Other mappings fit a request between half their committed size and all of it. The best fit needs the fewest bytes
//! committed up to the request or decommitted down to twice the request, ties going to the smallest, then the most
//! recently freed. A reused mapping is committed up to the committed end of the request, see span_huge_commit_end. One
//! that can decommit keeps committed pages beyond that, up to the committed end of twice the request, only within the
//! room left under the budget, as cached mappings save more faults than spare pages, cut at a huge page boundary in
//! transparent huge page mode; other mappings keep all their committed pages. A miss while
//! the cache holds mappings too large for the request evicts at least as many committed bytes as it maps, or a
//! program allocating smaller blocks after freeing larger ones would keep the larger ones cached until idle. With
//! hit_only set a miss neither counts the request nor sets commit_size: the fallback of the caller, a remap where
//! the old and new block are not live together or a new block, counts itself
static span_t*
huge_cache_pop(size_t alloc_size, size_t* commit_size, int hit_only, int advice) {
	size_t slack_limit = (alloc_size <= (SIZE_MAX / 2)) ? (alloc_size * 2) : SIZE_MAX;
	size_t reuse_limit = (alloc_size <= (SIZE_MAX / 5)) ? ((alloc_size * 5) / 2) : SIZE_MAX;
	span_t* best = 0;
	size_t best_cost = 0;
	size_t best_committed = 0;
	uint32_t best_decommit = 0;
	uint64_t now = monotonic_time_ms();
	huge_cache_lock_acquire();
	if (hit_only) {
		int fits = 0;
		for (uint32_t islot = 0; !fits && (islot < global_huge_cache.count); ++islot) {
			const huge_cache_slot_t* slot = global_huge_cache.slot + islot;
			if ((int)slot->advice != advice)
				continue;
			if (slot->decommit)
				fits = (slot->range >= alloc_size) && (slot->committed <= reuse_limit);
			else
				fits = (slot->committed >= alloc_size) && (slot->committed <= slack_limit);
		}
		if (!fits) {
			huge_cache_lock_release();
			return 0;
		}
	}
	global_huge_cache.live_request += alloc_size;
	huge_cache_epoch(now);
	size_t used = global_huge_cache.live + global_huge_cache.cached;
	uint32_t count = global_huge_cache.count;
	uint32_t best_slot = count;
	int too_large = 0;
	for (uint32_t islot = 0; islot < count; ++islot) {
		const huge_cache_slot_t* slot = global_huge_cache.slot + islot;
		if ((int)slot->advice != advice)
			continue;
		size_t committed = slot->committed;
		size_t cost = 0;
		if (slot->decommit) {
			if (slot->range < alloc_size)
				continue;
			if (committed > reuse_limit) {
				too_large = 1;
				continue;
			}
			if (committed < alloc_size)
				cost = alloc_size - committed;
			else if (committed > slack_limit)
				cost = committed - slack_limit;
		} else if ((committed < alloc_size) || (committed > slack_limit)) {
			continue;
		}
		if ((best_slot == count) || (cost < best_cost) || ((cost == best_cost) && (committed <= best_committed))) {
			best_slot = islot;
			best_cost = cost;
			best_committed = committed;
		}
	}
	if (hit_only && (best_slot == count)) {
		global_huge_cache.live_request -= alloc_size;
		huge_cache_lock_release();
		return 0;
	}
	size_t commit = alloc_size;
	size_t spare = 0;
	if (best_slot < count) {
		best = global_huge_cache.slot[best_slot].span;
		best_decommit = global_huge_cache.slot[best_slot].decommit;
		huge_cache_remove(best_slot);
		commit = span_huge_commit_end(best, alloc_size);
		size_t slack_end = span_huge_commit_end(best, slack_limit);
		if (best_committed > commit)
			spare = ((best_committed > slack_end) ? slack_end : best_committed) - commit;
		if (!best_decommit) {
			commit += spare;
			spare = 0;
		}
	}
	global_huge_cache.live += commit;
	size_t budget = huge_cache_budget();
	if (!best && too_large && (budget > used))
		budget = used;
	huge_cache_trim_t trim = {0};
	span_t* purge = huge_cache_evict(now, 0, budget, 0, &trim);
	if (spare) {
		used = global_huge_cache.live + global_huge_cache.cached;
		size_t room = (budget > used) ? (budget - used) : 0;
		size_t granularity = best->huge_thp ? os_thp_size : best->page_size;
		if (spare > room) {
			size_t end = commit + room;
			end -= end % granularity;
			spare = (end > commit) ? (end - commit) : 0;
		}
		commit += spare;
		global_huge_cache.live += spare;
	}
#if ENABLE_DECOMMIT
	// Until the caller has committed the rest or unmapped the mapping, or decommitted what it does not need
	if (best && (commit != span_huge_committed(best)))
		atomic_fetch_add_explicit(&global_huge_cache.unmapping, 1, memory_order_relaxed);
#endif
	huge_cache_unlock_unmap(purge, &trim);
	*commit_size = commit;
	return best;
}

#endif

//! Unmap every cached mapping for a map or commit that failed, however large it is, and wait for the mappings other
//  threads took out of the cache and are still unmapping or trimming. A thread finding the cache empty would otherwise
//  fail while the memory is on its way back to the system. Returns non-zero if the caller should try again, also if
//  nothing was cached, as another thread could just have released it
static int
huge_cache_release(uint64_t* start) {
#if HUGE_CACHE_SLOT_COUNT
	int expired = 0;
	// A mapping taken out to be trimmed goes back into the cache, and another thread waiting here can take it out again
	while (huge_cache_flush() && !expired)
		expired = memory_release_wait(&global_huge_cache.unmapping, start);
	return 1;
#else
	(void)sizeof(start);
	return 0;
#endif
}

//! Add a huge block span to the huge span list of its heap, which rpmalloc_heap_free_all releases. Only heaps
//  without an owner thread keep the list, as the huge blocks of a thread heap are freed by any thread, those go to
//  the global huge span list instead while unmap_on_finalize is set. The list links back through the prev pointer of
//  the huge block page, which is in no page list, so a free unlinks the span without walking the list
static void
span_huge_track(span_t* span) {
	heap_t* heap = span->heap;
	page_t* page = span_get_huge_page(span);
	span_t* head = heap->span_huge;
	span->next = head;
	page->prev = 0;
	if (head)
		span_get_huge_page(head)->prev = page;
	heap->span_huge = span;
	page->is_tracked = 1;
}

static void
span_huge_untrack(span_t* span) {
	heap_t* heap = span->heap;
	page_t* page = span_get_huge_page(span);
	page_t* prev = page->prev;
	span_t* next = span->next;
	if (prev)
		page_get_span(prev)->next = next;
	else
		heap->span_huge = next;
	if (next)
		span_get_huge_page(next)->prev = prev;
	page->is_tracked = 0;
}

#if !ENABLE_OVERRIDE
//! Huge block spans no heap tracks: of thread heaps, and of first class heaps released or made the heap of a thread.
//  Kept only while unmap_on_finalize is set, for rpmalloc_finalize to unmap them, and linked as the huge span list of
//  a heap. Any thread frees these blocks, so the list has a lock of its own, alone with the head in its cache line as
//  the huge allocations and frees write both. The override clears unmap_on_finalize, its builds have no list
typedef struct span_huge_global_t {
	span_t* head;
	atomic_uintptr_t lock;
	uint8_t padding[RPMALLOC_CACHE_LINE_SIZE - sizeof(span_t*) - sizeof(atomic_uintptr_t)];
} span_huge_global_t;
static RPMALLOC_CACHE_ALIGNED span_huge_global_t global_span_huge_line;
#define global_span_huge global_span_huge_line.head
#define global_span_huge_lock global_span_huge_line.lock

static void
span_huge_global_lock_acquire(void) {
	uintptr_t lock = 0;
	uint32_t spin = 0;
	while (!atomic_compare_exchange_weak_explicit(&global_span_huge_lock, &lock, 1, memory_order_acquire,
	                                              memory_order_relaxed)) {
		lock = 0;
		wait_spin(&spin);
	}
}

static void
span_huge_global_lock_release(void) {
	atomic_store_explicit(&global_span_huge_lock, 0, memory_order_release);
}

//! Add a chain of huge block spans flagged as globally tracked, linked both ways from first to last as the list is,
//  to the global huge span list
static void
span_huge_global_link(span_t* first, span_t* last) {
	span_huge_global_lock_acquire();
	span_t* head = global_span_huge;
	last->next = head;
	if (head)
		span_get_huge_page(head)->prev = span_get_huge_page(last);
	global_span_huge = first;
	span_huge_global_lock_release();
}

//! Add a huge block span no heap tracks to the global huge span list
static void
span_huge_global_add(span_t* span) {
	page_t* page = span_get_huge_page(span);
	page->prev = 0;
	page->is_global_tracked = 1;
	span_huge_global_link(span, span);
}

static void
span_huge_global_remove(span_t* span) {
	page_t* page = span_get_huge_page(span);
	span_huge_global_lock_acquire();
	page_t* prev = page->prev;
	span_t* next = span->next;
	if (prev)
		page_get_span(prev)->next = next;
	else
		global_span_huge = next;
	if (next)
		span_get_huge_page(next)->prev = prev;
	span_huge_global_lock_release();
	page->is_global_tracked = 0;
}

//! Unmap the huge blocks of the global huge span list through the memory interface of each, at finalize once every
//  other thread has finalized
static void
span_huge_global_unmap(void) {
	span_t* span = global_span_huge;
	global_span_huge = 0;
	while (span) {
		span_t* span_next = span->next;
#if HUGE_CACHE_SLOT_COUNT
		if (!span->configured)
			huge_cache_live_sub(span_huge_committed(span), (size_t)span->page_request * span->page_size);
#endif
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		span_memory_interface(span)->memory_unmap(span, span->offset, span->mapped_size);
		span = span_next;
	}
}
#endif

//! Free a huge block by caching or unmapping its mapping. The span leaves the huge span list of its heap, or the
//  global one, first: the list must hold only live blocks for rpmalloc_heap_free_all. Blocks of a heap with its own
//  memory interface or page name bypass the cache. Kept out of line so the generic free path, taken by every
//  cross-thread free, needs no stack frame
static NOINLINE void
span_deallocate_huge(span_t* span) {
#if ENABLE_STATISTICS
	statistics_sub_saturating(&global_statistics.huge_alloc, span_huge_committed(span));
	atomic_fetch_sub_explicit(&span->heap->huge_block_count, 1, memory_order_relaxed);
#endif
#if RPMALLOC_HEAP_STATISTICS
	if (span->heap) {
		_rpmalloc_span_stat_huge_sub(span, mapped_size, span->mapped_size);
#if ENABLE_DECOMMIT
		_rpmalloc_span_stat_huge_sub(span, committed_size, span_huge_committed(span));
#else
		_rpmalloc_span_stat_huge_sub(span, committed_size, span->mapped_size);
#endif
		_rpmalloc_span_stat_huge_sub(span, allocated_size, (size_t)span->page_size * (size_t)span->page_request);
	}
#endif
	page_t* page = span_get_huge_page(span);
	if (page->is_tracked)
		span_huge_untrack(span);
#if !ENABLE_OVERRIDE
	else if (page->is_global_tracked)
		span_huge_global_remove(span);
#endif
	if (UNEXPECTED(span->configured)) {
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		span->memory_interface->memory_unmap(span, span->offset, span->mapped_size);
		return;
	}
#if HUGE_CACHE_SLOT_COUNT
	if (huge_cache_push(span))
		return;
#endif
#if ENABLE_STATISTICS
	statistics_span_unmap(span);
#endif
	global_memory_interface->memory_unmap(span, span->offset, span->mapped_size);
}

//! Generic free path, for the frees the fast path of block_deallocate_heap does not take. This is
//  span_deallocate_block, or span_deallocate_block_unchecked wrapped by it in assert builds with first class heaps.
//  The second cross-thread free in a row into a page can begin a chain in the thread context (see
//  thread_free_chain_begin), and later ones are linked into it without atomic operations. A free into another page
//  pushes any chain and the block at once and makes the page the chain page, adding only that store to the plain
//  push, as random cross-thread frees rarely hit the same page twice in a row. The chain limit check reads the block
//  size from the page line the free has already read
static NOINLINE CODE_ALIGNED void
SPAN_DEALLOCATE_BLOCK(page_t* page, void* block) {
	if (UNEXPECTED(page->page_type == PAGE_HUGE)) {
		span_deallocate_huge(page_get_span(page));
		return;
	}
	if (UNEXPECTED(atomic_load_explicit(&page->has_realigned, memory_order_relaxed)))
		block = page_block_containing(page, block);

	int is_thread_local = page_is_thread_heap(page);
	if (EXPECTED(is_thread_local != 0)) {
		page_put_local_free_block(page, block);
	} else {
		thread_context_t* thread = &global_thread;
		if (EXPECTED(thread->chain_page == page)) {
			uint32_t chain_count = thread->chain_count;
			if (UNEXPECTED(!chain_count)) {
				thread_free_chain_begin(page, block);
				return;
			}
			rpmalloc_assert(!(page_block_offset(page, block) % page->block_size),
			                "Block pointer is not aligned to start of block");
			rpmalloc_assert(page->page_type <= PAGE_MEDIUM_SMALL, "Chained free into a page type not batched");
#if RPMALLOC_FIRST_CLASS_HEAPS
			rpmalloc_assert(!page->heap_first_class, "Chained free into a page of a first class heap");
#endif
			*thread->chain_link = block;
			thread->chain_link = &((block_t*)block)->next;
			thread->chain_count = ++chain_count;
#if THREAD_FREE_CHAIN_LIMIT_BYTES
			if (UNEXPECTED((chain_count * page->block_size) >= THREAD_FREE_CHAIN_LIMIT_BYTES))
				thread_free_chain_flush(thread);
#endif
			return;
		}
		if (UNEXPECTED(thread->chain_count != 0)) {
			thread_free_chain_switch_flush(page, block);
			return;
		}
		thread->chain_page = page;
		page_put_thread_free_block(page, block);
	}
}

#if ENABLE_ASSERTS && RPMALLOC_FIRST_CLASS_HEAPS
//! Generic free path marking a first class heap as used, see heap_use_enter. A huge block no longer tracked by its
//  heap can be freed by any thread
static NOINLINE void
span_deallocate_block(page_t* page, void* block) {
	heap_t* heap = page->heap;
	int taken = 0;
	if ((page->page_type != PAGE_HUGE) || page->is_tracked)
		taken = heap_use_enter(heap);
	span_deallocate_block_unchecked(page, block);
	heap_use_leave(heap, taken);
}
#endif

////////////
///
/// Block interface
///
//////

static inline span_t*
block_get_span(block_t* block) {
	return (span_t*)((uintptr_t)block & SPAN_MASK);
}

//! Free a block. The owned heap is a first class heap the caller owns and allocated the block from, or null for the
//  thread heap. The fast path takes a block whose slot key matches the owned heap, which it does only while that heap
//  owns the page and the page is not full and not huge. Key and page load from one slot table entry, so the check
//  does not wait on a load of the page structure. The thread heap is read after those loads are issued: thread local
//  storage access is a call on some platforms, and loads do not move across it
static inline void
block_deallocate_heap(block_t* block, heap_t* owned_heap) {
	page_slot_t* slot = block_get_slot(block);
	page_t* page = slot->page;
	uintptr_t key = atomic_load_explicit(&slot->key, memory_order_relaxed);
#if defined(__GNUC__) || defined(__clang__)
	// Keep the AArch64 machine outliner from moving the compare out of the free fast path into a call
	__asm__("" : "+r"(key));
#endif
	if (!owned_heap)
		owned_heap = get_thread_heap();

	if (EXPECTED(key == page_key(owned_heap))) {
		block->next = page->local_free;
		page->local_free = block;
		_rpmalloc_stat_add_free(page->heap, page->size_class, 1);
		_rpmalloc_heap_stat_blocks(owned_heap, page->block_size, -1);
		if (UNEXPECTED(--page->block_used == 0))
			page_available_to_free(page);
	} else {
		span_deallocate_block(page, block);
	}
}

static inline void
block_deallocate(block_t* block) {
	block_deallocate_heap(block, 0);
}

//! Size from the given address to the end of its block. An offset within a page fits 32 bits, and a 32-bit modulo
//  is several times cheaper than a 64-bit one
static inline size_t
block_usable_size(block_t* block) {
	page_t* page = block_get_page(block);
	if (EXPECTED(page->page_type <= PAGE_LARGE)) {
		uint32_t block_offset = page_block_offset(page, block);
		return page->block_size - (block_offset % page->block_size);
	} else {
		span_t* span = block_get_span(block);
		return ((size_t)span->page_size * (size_t)span->page_request) - (size_t)pointer_diff(block, span);
	}
}

////////////
///
/// Heap interface
///
//////

//! Waiters spin on a load until the lock is free, not on the exchange: a failed exchange by each waiter takes the
//  line from the holder, which in a burst of thread starts or exits slowed down the holder
static inline void
heap_lock_acquire(void) {
	uintptr_t lock = 0;
	uintptr_t this_lock = get_thread_id();
	uint32_t spin = 0;
	while (!atomic_compare_exchange_strong(&global_heap_lock, &lock, this_lock)) {
		do {
			wait_spin(&spin);
		} while (atomic_load_explicit(&global_heap_lock, memory_order_relaxed));
		lock = 0;
	}
}

static inline void
heap_lock_release(void) {
	rpmalloc_assert((uintptr_t)atomic_load_explicit(&global_heap_lock, memory_order_relaxed) == get_thread_id(),
	                "Bad heap lock");
	atomic_store_explicit(&global_heap_lock, 0, memory_order_release);
}

//! Check if the calling thread holds the heap lock
static inline int
heap_lock_is_held(void) {
	return ((uintptr_t)atomic_load_explicit(&global_heap_lock, memory_order_relaxed) == get_thread_id());
}

static inline int
heap_lock_try_acquire(void);

//! Only try to take the heap lock, for a call that is repeated anyway
#define HEAP_LOCK_TRY 0
//! Wait for the heap lock for a moment
#define HEAP_LOCK_WAIT 1
//! Wait for the heap lock for a moment unless a free gave up on it before, or a thread freeing many blocks would wait
//  for each of them
#define HEAP_LOCK_WAIT_FREE 2

//! Take the heap lock unless the calling thread holds it, waiting for up to HEAP_LOCK_WAIT_MS if the mode is to wait.
//  The sweep of a retired heap and the statistics dump can hold the lock far longer than the other lock sections, which
//  neither a free nor a trim must wait for. Returns non-zero if it was taken
static int
heap_lock_acquire_bounded(int mode) {
	uint32_t spin = 0;
	uint64_t start = 0;
	int given_up = heap_lock_is_held() || test_heap_lock_busy();
	while (!given_up && !heap_lock_try_acquire()) {
		given_up = (mode == HEAP_LOCK_TRY);
		if (mode == HEAP_LOCK_WAIT_FREE)
			given_up = (atomic_load_explicit(&global_heap_blocks_left, memory_order_relaxed) != 0);
		if (given_up)
			break;
		wait_spin(&spin);
		if (spin >= WAIT_SPIN_YIELD_THRESHOLD) {
			uint64_t now = monotonic_time_ms();
			if (!start) {
				start = now;
			} else if ((now - start) >= heap_lock_wait_ms()) {
				given_up = 1;
				test_heap_lock_count(rpmalloc_test_heap_lock_waited_out);
			}
		}
	}
	if (UNEXPECTED(given_up))
		test_heap_lock_count(rpmalloc_test_heap_lock_given_up);
	return !given_up;
}

//! Take the heap lock only if no thread holds it, without waiting. Returns non-zero if it was taken
static inline int
heap_lock_try_acquire(void) {
	uintptr_t unlocked = 0;
	return !atomic_load_explicit(&global_heap_lock, memory_order_relaxed) &&
	       atomic_compare_exchange_strong_explicit(&global_heap_lock, &unlocked, get_thread_id(), memory_order_acquire,
	                                               memory_order_relaxed);
}

//! Set or clear a bit of the queued heap hint after its queues changed, with the heap lock held. The hint is read
//  without the lock and only written when the bit changes
static inline void
heap_queued_update(unsigned int bit, int queued) {
	unsigned int hint = atomic_load_explicit(&global_heap_queued, memory_order_relaxed);
	unsigned int update = queued ? (hint | bit) : (hint & ~bit);
	if (update != hint)
		atomic_store_explicit(&global_heap_queued, update, memory_order_relaxed);
}

//! Link a heap into the list of heaps in use, with the heap lock held
static inline void
heap_used_link(heap_t* heap) {
	heap->next = global_heap_used;
	heap->prev = 0;
	if (global_heap_used)
		global_heap_used->prev = heap;
	global_heap_used = heap;
}

#if RPMALLOC_FIRST_CLASS_HEAPS
//! Take a free configuration entry, mapping a block of them if none is free
static heap_config_entry_t*
heap_config_entry_allocate(void) {
	heap_lock_acquire();
	heap_config_entry_t* entry = global_heap_config_free;
	if (entry)
		global_heap_config_free = entry->next;
	heap_lock_release();
	if (entry)
		return entry;
	size_t block_size = global_config.page_size;
	size_t offset = 0;
	size_t mapped_size = 0;
	heap_config_block_t* block = memory_interface_map(block_size, 0, &offset, &mapped_size);
#if ENABLE_DECOMMIT
	if (block && memory_interface_commit_on_demand(global_memory_interface) &&
	    (global_memory_interface->memory_commit(block, block_size) != 0)) {
		global_memory_interface->memory_unmap(block, offset, mapped_size);
		block = 0;
	}
#endif
	if (!block)
		return 0;
	block->offset = offset;
	block->mapped_size = mapped_size;
	size_t header_size =
	    sizeof(heap_config_entry_t) *
	    ((sizeof(heap_config_block_t) + sizeof(heap_config_entry_t) - 1) / sizeof(heap_config_entry_t));
	size_t count = (block_size - header_size) / sizeof(heap_config_entry_t);
	heap_config_entry_t* first = (heap_config_entry_t*)pointer_offset(block, header_size);
	for (size_t ientry = 1; ientry < count; ++ientry)
		first[ientry].next = (ientry + 1 < count) ? (first + ientry + 1) : 0;
	heap_lock_acquire();
	block->next = global_heap_config_block;
	global_heap_config_block = block;
	if (count > 1) {
		first[count - 1].next = global_heap_config_free;
		global_heap_config_free = first + 1;
	}
	heap_lock_release();
	return first;
}
#endif

//! Get the memory interface and the mapping name, null for the global name, for a span or huge block the heap
//  maps. Only a configured heap looks up its entry, under the heap lock
static const rpmalloc_interface_t*
heap_memory_interface(heap_t* heap, const char** page_name) {
	*page_name = 0;
#if RPMALLOC_FIRST_CLASS_HEAPS
	if (UNEXPECTED(heap->first_class & HEAP_CONFIGURED)) {
		const rpmalloc_interface_t* memory_interface = global_memory_interface;
		heap_lock_acquire();
		for (heap_config_entry_t* entry = global_heap_config; entry; entry = entry->next) {
			if (entry->heap == heap) {
				if (entry->memory_interface)
					memory_interface = entry->memory_interface;
				*page_name = entry->page_name;
				break;
			}
		}
		heap_lock_release();
		return memory_interface;
	}
#else
	(void)sizeof(heap);
#endif
	return global_memory_interface;
}

static inline heap_t*
heap_initialize(void* block) {
	heap_t* heap = block;
	memset_const(heap, 0, sizeof(heap_t));
	heap->id = 1 + atomic_fetch_add_explicit(&global_heap_id, 1, memory_order_relaxed);
	return heap;
}

//! Take a heap, for a first class heap request if first_class is set. A thread heap request takes a released thread
//  heap, then a released first class heap holding spans, then one holding no live block, then a pristine heap. A
//  first class request needs a heap holding no block and takes only the last two. The first class flag of a taken
//  released heap is cleared, a first class request sets it again: no first class function is called on a released
//  heap, so cross-thread frees into its pages can be chained, into those it already has once they are initialized
//  again for a size class. A new mapping is carved into as many heaps as fit, the extras joining the pristine heaps,
//  rather than mapping (and with huge pages committing) a page per heap. Only the first heap records the mapping,
//  and unmaps it at finalize. Creation is serialized through global_heap_creating, so a burst of thread starts maps
//  one block while the other requests wait for its heaps. The callers have initialized the allocator
static heap_t*
heap_allocate_new(int first_class) {
	heap_lock_acquire();
	uint32_t spin = 0;
	while (1) {
		// Skip the heaps an orphan pass is using, at most a batch for each thread in one. The passes take the oldest
		// heaps, so one at the top means they took every queued heap, and nothing walks the links of the ones below
		heap_t** queued = &global_heap_queue;
		while (*queued && (atomic_load_explicit(&(*queued)->orphaned, memory_order_acquire) == HEAP_ORPHANING))
			queued = &(*queued)->next;
		if (!first_class && (*queued || global_heap_queue_first_class)) {
			heap_t* heap;
			if (*queued) {
				heap = *queued;
				*queued = heap->next;
				++global_heap_adopted;
				// The top heap is orphaned only if every queued heap is or is being orphaned, and if it is the oldest
				// heap no pass has taken, passes took all the heaps below. The new top needs no prev link, the orphan
				// pass never walks up from it
				rpmalloc_assert(
				    !global_heap_orphan_next || !atomic_load_explicit(&heap->orphaned, memory_order_relaxed),
				    "Heap above the oldest heap not orphaned is orphaned");
				if (!global_heap_orphan_next)
					atomic_store_explicit(&heap->orphaned, 0, memory_order_relaxed);
				else if (global_heap_orphan_next == heap)
					global_heap_orphan_next = 0;
				else if (global_heap_orphan_linked == heap)
					global_heap_orphan_linked = global_heap_queue;
				heap_queued_update(1U, global_heap_queue != 0);
			} else {
				heap = global_heap_queue_first_class;
				global_heap_queue_first_class = heap->next;
				heap_queued_update(2U, global_heap_queue_first_class || global_heap_queue_first_class_empty);
			}
			heap_used_link(heap);
			heap_lock_release();
			if (heap->release_trim) {
				heap->release_trim = 0;
				heap_release_free_pages(heap);
			}
			heap->first_class = 0;
			return heap;
		}
		if (global_heap_queue_first_class_empty) {
			heap_t* heap = global_heap_queue_first_class_empty;
			global_heap_queue_first_class_empty = heap->next;
			heap_queued_update(2U, global_heap_queue_first_class || global_heap_queue_first_class_empty);
			heap_used_link(heap);
			heap_lock_release();
			heap->release_trim = 0;
			heap->first_class = 0;
			return heap;
		}
		if (global_heap_pristine) {
			heap_t* heap = global_heap_pristine;
			global_heap_pristine = heap->next;
			heap_used_link(heap);
			heap_lock_release();
			return heap;
		}
		if (!global_heap_creating)
			break;
		heap_lock_release();
		wait_spin(&spin);
		heap_lock_acquire();
	}
	global_heap_creating = 1;
	heap_lock_release();

	size_t aligned_heap_size = HEAP_ALIGNMENT * ((sizeof(heap_t) + (HEAP_ALIGNMENT - 1)) / HEAP_ALIGNMENT);
	size_t block_size = get_page_aligned_size(aligned_heap_size);
	size_t offset = 0;
	size_t mapped_size = 0;
	block_t* block = memory_interface_map(block_size, 0, &offset, &mapped_size);
#if ENABLE_DECOMMIT
	if (block && memory_interface_commit_on_demand(global_memory_interface) &&
	    (global_memory_interface->memory_commit(block, block_size) != 0)) {
		global_memory_interface->memory_unmap(block, offset, mapped_size);
		block = 0;
	}
#endif
	if (!block) {
		heap_lock_acquire();
		global_heap_creating = 0;
		heap_lock_release();
		return 0;
	}

	heap_t* heap = heap_initialize((void*)block);
	heap->offset = (uint32_t)offset;
	heap->mapped_size = mapped_size;

	size_t heap_count = mapped_size / aligned_heap_size;
	heap_t* chain_head = 0;
	heap_t* chain_tail = 0;
	heap_t* extra_heap = (heap_t*)pointer_offset(heap, aligned_heap_size);
	for (size_t iheap = 1; iheap < heap_count; ++iheap) {
		heap_initialize((void*)extra_heap);
		if (!chain_tail)
			chain_tail = extra_heap;
		extra_heap->next = chain_head;
		chain_head = extra_heap;
		extra_heap = (heap_t*)pointer_offset(extra_heap, aligned_heap_size);
	}

	heap_lock_acquire();
	if (chain_tail) {
		chain_tail->next = global_heap_pristine;
		global_heap_pristine = chain_head;
	}
	global_heap_creating = 0;
	heap_used_link(heap);
	heap_lock_release();
	return heap;
}

//! Unmap a heap block through its first heap, which records the mapping. Only done at finalize: the heaps carved
//  from a block go to unrelated threads and first class owners, so a block can be unmapped only once none is live.
//  A block is committed whole after its map where mappings commit on demand
static void
heap_unmap(heap_t* heap) {
#if ENABLE_STATISTICS
	if (os_commit_on_demand())
		statistics_unmap_active(global_memory_interface, heap->mapped_size);
#endif
	global_memory_interface->memory_unmap(heap, heap->offset, heap->mapped_size);
}

//! A reused heap keeps its statistics counters, they count the blocks live in its pages whatever thread owns it
static heap_t*
heap_allocate(int first_class) {
	heap_t* heap = heap_allocate_new(first_class);
	if (heap) {
		heap->policy = 0;
		heap->owner_thread = get_thread_id();
#if ENABLE_STATISTICS
		atomic_fetch_add_explicit(&global_statistics.heap_count, 1, memory_order_relaxed);
#endif
	}
	return heap;
}

//! Check if the heap holds a span. A released first class heap no longer tracks its huge blocks. With heap
//  statistics, the untracked huge blocks it allocated as the heap of a thread count in it until freed, so it is not
//  handed to a first class request as holding nothing meanwhile
static int
heap_has_spans(heap_t* heap) {
	uintptr_t spans = (uintptr_t)heap->span_full | (uintptr_t)heap->span_huge;
	for (uint32_t itype = 0; itype < 4; ++itype)
		spans |= (uintptr_t)heap->span_partial[itype];
#if RPMALLOC_HEAP_STATISTICS
	spans |= (uintptr_t)atomic_load_explicit(&heap->stats.huge_mapped_size, memory_order_relaxed);
#endif
	return (spans != 0);
}

//! Retire a page whose thread free list, taken with the given token, holds every used block, count of them. A page
//  kept as the last available page of its size class gets the blocks in its local free list
static FORCEINLINE void
heap_page_retire(heap_t* heap, page_t* page, unsigned long long token, uint32_t count) {
	if (count) {
		block_t* block;
		page_block_from_thread_free_list(page, token, &block);
		if ((heap->page_available[page->size_class] == page) && !page->next) {
			if (page->local_free) {
				block_t* tail = block;
				while (tail->next)
					tail = tail->next;
				tail->next = page->local_free;
			}
			page->local_free = block;
		}
		page->remote_fed = 1;
		page->block_used = 0;
		_rpmalloc_stat_add_free(heap, page->size_class, count);
		_rpmalloc_heap_stat_blocks(heap, page->block_size, -(int32_t)count);
	}
	page_available_to_free(page);
}

#if RPMALLOC_FIRST_CLASS_HEAPS
//! Free a page of a retired heap left without used blocks that page_available_to_free kept as the last available page
//  of its size class, for the next allocations of the class, which a retired heap no longer makes: it would stay
//  committed until the heap is unmapped. A queued page is freed once taken from the pending list
static void
heap_retired_page_free_kept(heap_t* heap, page_t* page) {
	if (page->is_free || (atomic_load_explicit(&page->thread_free, memory_order_relaxed) & THREAD_FREE_QUEUED))
		return;
	heap->page_available[page->size_class] = 0;
	heap_page_free(heap, page);
}

//! Collect the blocks other threads freed into the pages of a retired heap, all flagged full at its retirement but the
//  queued ones (see heap_retire_pages). A page is unflagged and freed once its last block is freed, also the last
//  available page of its size class, a queued page is then freed when taken from the pending list. Returns the number
//  of blocks freed
static size_t
heap_retired_collect_thread_free(heap_t* heap) {
	size_t freed = 0;
	for (uint32_t itype = 0; itype < 4; ++itype) {
		if (!atomic_load_explicit(&heap->thread_free[itype], memory_order_relaxed))
			continue;
		block_t* block = (block_t*)atomic_exchange_explicit(&heap->thread_free[itype], 0, memory_order_acquire);
		while (block) {
			block_t* next = block->next;
			page_t* page = block_get_page(block);
			rpmalloc_assert(page->heap == heap, "Page of a retired heap orphaned");
			rpmalloc_assert(page->block_used > 0, "Page block use counter out of sync");
			block->next = page->local_free;
			page->local_free = block;
			page->remote_fed = 1;
			--page->block_used;
			++freed;
			_rpmalloc_stat_add_free(heap, page->size_class, 1);
			_rpmalloc_heap_stat_blocks(heap, page->block_size, -1);
			if (!page->block_used) {
				if (page->is_full) {
					page_full_to_available(page);
				} else {
					unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
					atomic_store_explicit(&page->thread_free, token & THREAD_FREE_QUEUED, memory_order_relaxed);
				}
				page_available_to_free(page);
				heap_retired_page_free_kept(heap, page);
			}
			block = next;
		}
	}
#if ENABLE_LEAK_DETECTION
	atomic_fetch_sub_explicit(&heap->thread_free_count, freed, memory_order_relaxed);
#endif
	return freed;
}

//! Take the pages of a retired heap from its pending list, each queued at the retirement or the first page of the free
//  pages a sweep took, handed back once decommitted (see heap_retired_decommit). A page whose thread free list holds
//  every used block is freed, also the last available page of its size class, the others are flagged full taking that
//  list, as heap_retire_pages does. Returns the number of blocks freed, plus one for each page taken
static size_t
heap_retired_collect_pending(heap_t* heap) {
	size_t freed = 0;
	page_t* page = (page_t*)atomic_exchange_explicit(&heap->page_pending, 0, memory_order_acquire);
	while (page) {
		page_t* next = page->pending_next;
		if (page->is_free) {
			++freed;
			page = next;
			continue;
		}
		unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_acquire);
		uint32_t count;
		int retire;
		do {
			count = (uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK);
			retire = !(token & THREAD_FREE_FULL) && (count == page->block_used);
		} while (!atomic_compare_exchange_weak_explicit(&page->thread_free, &token, retire ? 0 : THREAD_FREE_FULL,
		                                                memory_order_acq_rel, memory_order_acquire));
		freed += (size_t)count + 1;
		if (retire) {
			heap_page_retire(heap, page, token, count);
			heap_retired_page_free_kept(heap, page);
		} else if (count) {
			block_t* block;
			page_block_from_thread_free_list(page, token, &block);
			block_t* tail = block;
			while (tail->next)
				tail = tail->next;
			tail->next = page->local_free;
			page->local_free = block;
			page->remote_fed = 1;
			page->block_used -= count;
			_rpmalloc_stat_add_free(heap, page->size_class, count);
			_rpmalloc_heap_stat_blocks(heap, page->block_size, -(int32_t)count);
		}
		page = next;
	}
	return freed;
}

//! Check if other threads freed blocks into the pages of a retired heap, or handed back pages, since its last sweep
static inline int
heap_retired_has_freed(heap_t* heap) {
	uintptr_t freed = atomic_load_explicit(&heap->page_pending, memory_order_relaxed);
	for (uint32_t itype = 0; itype < 4; ++itype)
		freed |= atomic_load_explicit(&heap->thread_free[itype], memory_order_relaxed);
	return (freed != 0);
}

//! Take the committed free pages of a swept retired heap off its free lists, for the caller to decommit once it dropped
//  the heap lock, as the orphan pass does with the free pages of the heaps it orphans: their committed size leaves the
//  heap statistics and they are marked as orphan heap pages, so the decommit counts them nowhere. A retired heap
//  allocates no more and keeps no free page committed, the pages stay off its lists until it is unmapped. The decommit
//  window does not run while the sweep collects (see heap_retired_sweep), the decommit rules of the other paths apply
//  here: nothing is taken from a heap with the OFF decommit policy, or past a page that cannot be decommitted
//  (decommit disabled, an interface without commit and decommit functions, a page smaller than the commit unit), as in
//  heap_page_free_decommit_from. The committed free pages head the free lists, as the retirement decommitted those it
//  held (see heap_retire_pages) and a freed page is pushed to the head
static page_t*
heap_retired_take_free_pages(heap_t* heap) {
	if (heap_decommit_policy(heap) == RPMALLOC_DECOMMIT_OFF)
		return 0;
	page_t* chain = 0;
	for (uint32_t itype = 0; itype < 4; ++itype) {
		page_t* page = heap->page_free[itype];
		while (page && !page->is_decommitted && page_can_decommit(page)) {
			page_t* next = page->next;
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
			heap->stats.committed_size -= page->commit_size;
#endif
			page->heap = &global_heap_orphan;
			page->next = chain;
			chain = page;
			heap_page_free_commit_dec(heap, itype);
			page = next;
		}
		heap->page_free[itype] = page;
		if (!page)
			heap->page_free_tail[itype] = 0;
	}
	return chain;
}

//! Work a sweep of a retired heap leaves for its caller once the heap lock is dropped: the free pages of the heap to
//  decommit, or the spans to unmap of a heap it found without used blocks
typedef struct heap_retired_work_t {
	heap_t* heap;
	page_t* decommit;
	span_t* unmap;
} heap_retired_work_t;

//! Free every block of a heap tracking no huge block as heap_free_all does, with the heap lock held, but take its spans
//  rather than unmap them, chained through their next pointer, for the caller to unmap with span_chain_unmap once it
//  dropped the lock. The leak detection of rpmalloc_dump_statistics walks the spans of the listed heaps under the lock
static span_t*
heap_free_all_take_spans(heap_t* heap) {
	rpmalloc_assert(!heap->span_huge, "Heap freed under the heap lock tracking huge blocks");
	span_t* chain = heap->span_full;
	heap->span_full = 0;
	for (uint32_t itype = 0; itype < 4; ++itype) {
		span_t* span = heap->span_partial[itype];
		if (!span)
			continue;
		span_t* tail = span;
		while (tail->next)
			tail = tail->next;
		tail->next = chain;
		chain = span;
		heap->span_partial[itype] = 0;
	}
	heap_free_all(heap);
	return chain;
}

//! Unmap a chain of spans taken from a heap, through the memory interface of each
static void
span_chain_unmap(span_t* span) {
	while (span) {
		span_t* span_next = span->next;
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		span_memory_interface(span)->memory_unmap(span, span->offset, span->mapped_size);
		span = span_next;
	}
}

//! Sweep one retired configured heap, round robin, with the heap lock held. Only what other threads freed since is
//  read, the heap level thread free lists and the pending list: each used block counted in retired_used comes back
//  through one of them (see heap_retire_pages), so a sweep walks no page. A freeing thread touches the page
//  last in the push handing over the block or the page, before the sweep takes the list, and a queued page is counted
//  until the sweep takes it from the pending list. A sweep finding nothing freed stores nothing but the next
//  heap to sweep, when that changes. The pages a sweep frees are not decommitted under the lock, the decommit window
//  does not run while it collects: once the heap stays retired, holding used blocks or, with heap statistics, untracked
//  huge blocks it allocated as the heap of a thread, its committed free pages are taken for the caller to decommit
//  after it dropped the lock, counted as one more used block until they are handed back. A heap left with neither is
//  unlinked and queued for reuse as a configured heap released holding no live block is, its spans taken for the caller
//  to unmap through their memory interface once it dropped the lock, so no sweep takes the lock again. The caller
//  checks that a heap is retired
static void
heap_retired_sweep(heap_retired_work_t* work) {
	test_sweep_hold();
	heap_t* heap = global_heap_configured_sweep ? global_heap_configured_sweep : global_heap_configured;
	if (global_heap_configured_sweep != heap->next)
		global_heap_configured_sweep = heap->next;
	int collected = heap_retired_has_freed(heap);
	if (collected) {
		heap->orphaning = 1;
		size_t freed = heap_retired_collect_thread_free(heap);
		if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
			freed += heap_retired_collect_pending(heap);
		heap->orphaning = 0;
		rpmalloc_assert(freed <= heap->retired_used, "Retired heap used block count out of sync");
		heap->retired_used -= freed;
	}
	int live = (heap->retired_used != 0);
#if RPMALLOC_HEAP_STATISTICS
	if (atomic_load_explicit(&heap->stats.huge_mapped_size, memory_order_relaxed))
		live = 1;
#endif
	if (live) {
		if (collected) {
			work->decommit = heap_retired_take_free_pages(heap);
			if (work->decommit) {
				work->heap = heap;
				++heap->retired_used;
			}
		}
		return;
	}
	if (heap->prev)
		heap->prev->next = heap->next;
	else
		global_heap_configured = heap->next;
	if (heap->next)
		heap->next->prev = heap->prev;
	heap_queued_update(4U, global_heap_configured != 0);
	work->unmap = heap_free_all_take_spans(heap);
	heap->first_class = 1;
	heap->next = global_heap_queue_first_class_empty;
	global_heap_queue_first_class_empty = heap;
	heap_queued_update(2U, 1);
}

//! Merge two chains of pages linked through their next pointer, each sorted by address, into one
static page_t*
page_chain_merge(page_t* first, page_t* second) {
	page_t* head = 0;
	page_t** link = &head;
	while (first && second) {
		if ((uintptr_t)first->block_start <= (uintptr_t)second->block_start) {
			*link = first;
			first = first->next;
		} else {
			*link = second;
			second = second->next;
		}
		link = &(*link)->next;
	}
	*link = first ? first : second;
	return head;
}

//! Sort a chain of pages linked through their next pointer by address. Bottom up merge sort, each slot holding a
//  sorted run of twice the pages of the slot before it, so the slots cover any number of pages a process can map
static page_t*
page_chain_sort(page_t* chain) {
	page_t* run[32] = {0};
	while (chain) {
		page_t* merged = chain;
		chain = chain->next;
		merged->next = 0;
		uint32_t irun = 0;
		while (run[irun]) {
			merged = page_chain_merge(run[irun], merged);
			run[irun++] = 0;
		}
		run[irun] = merged;
	}
	page_t* sorted = 0;
	for (uint32_t irun = 0; irun < 32; ++irun) {
		if (run[irun])
			sorted = page_chain_merge(run[irun], sorted);
	}
	return sorted;
}

//! Decommit the free pages a sweep took from a retired heap through the memory interface of their span, without the
//  heap lock. The pages are sorted by address so each run of contiguous pages committed up to the next takes one
//  call, as in heap_page_free_decommit_batch, a run whose decommit is refused stays committed. Then the first page is
//  handed back through the pending list of the heap, as a freeing thread hands back a queued page, so the next sweep
//  of the heap counts the pages freed. The push is the last access to the heap and its pages, which are not unmapped
//  before it
static void
heap_retired_decommit(heap_t* heap, page_t* chain) {
	chain = page_chain_sort(chain);
	for (page_t* first = chain; first;) {
		size_t page_size = page_get_size(first);
		page_t* last = first;
		while (last->next && (last->commit_size == page_size) &&
		       (pointer_offset(page_memory_start(last), page_size) == page_memory_start(last->next)))
			last = last->next;
		page_t* next = last->next;
		void* start = page_memory_start(first);
		size_t size = (size_t)pointer_diff(pointer_offset(page_memory_start(last), last->commit_size), start);
		const rpmalloc_interface_t* memory_interface = span_memory_interface(page_get_span(first));
		if (!size || (memory_interface->memory_decommit(start, size) == 0)) {
			for (page_t* page = first; page != next; page = page->next)
				page_set_decommitted(page, memory_interface);
		}
		first = next;
	}
	uintptr_t head = atomic_load_explicit(&heap->page_pending, memory_order_relaxed);
	do {
		chain->pending_next = (page_t*)head;
	} while (!atomic_compare_exchange_weak_explicit(&heap->page_pending, &head, (uintptr_t)chain, memory_order_release,
	                                                memory_order_relaxed));
}

//! Do the work a sweep left once the heap lock is dropped: decommit the free pages it took, or unmap the spans of the
//  heap it found without used blocks through their memory interface
static void
heap_retired_sweep_finish(const heap_retired_work_t* work) {
	if (work->decommit)
		heap_retired_decommit(work->heap, work->decommit);
	span_chain_unmap(work->unmap);
}

//! Sweep a retired heap from the thread collect and trim calls. They only try the heap lock, once, and skip the sweep
//  if another thread holds it, so a call never waits for the lock. A call that gets it holds it while the sweep
//  collects the blocks freed into the heap since its last sweep, and a sweep finding nothing freed stores nothing
static NOINLINE void
heap_retired_collect(void) {
	if (!heap_lock_try_acquire())
		return;
	heap_retired_work_t work = {0, 0, 0};
	if (global_heap_configured)
		heap_retired_sweep(&work);
	heap_lock_release();
	heap_retired_sweep_finish(&work);
}
#endif

//! Take the oldest heaps from the queue of released heaps for an orphan pass, by flagging them, if they were released
//  at least the delay ago and at most HEAP_ORPHAN_BATCH of them. The heap lock is held. Returns the number of heaps
//  taken
static uint32_t
heap_orphan_take(heap_t** orphan, uint64_t now, uint64_t delay_ms) {
	uint32_t orphan_count = 0;
	heap_t* queued = global_heap_orphan_next;
	if (queued && ((now < global_heap_orphan_next_ms) || ((now - global_heap_orphan_next_ms) < delay_ms)))
		queued = 0;
	if (queued) {
		for (heap_t* above = global_heap_queue; above != global_heap_orphan_linked; above = above->next) {
			rpmalloc_assert(above->next, "Linked heap not in the queue of released heaps");
			above->next->prev = above;
		}
		global_heap_orphan_linked = global_heap_queue;
	}
	while (queued && (orphan_count < HEAP_ORPHAN_BATCH)) {
		test_orphan_pass_walked();
		if ((now < queued->release_ms) || ((now - queued->release_ms) < delay_ms))
			break;
		rpmalloc_assert(!queued->first_class, "First class heap in the queue of released thread heaps");
		rpmalloc_assert(!atomic_load_explicit(&queued->orphaned, memory_order_relaxed), "Queued heap orphaned twice");
		atomic_store_explicit(&queued->orphaned, HEAP_ORPHANING, memory_order_relaxed);
		orphan[orphan_count++] = queued;
		// The prev pointer of the top heap is not kept
		queued = (queued != global_heap_queue) ? queued->prev : 0;
	}
	if (orphan_count) {
		global_heap_orphan_next = queued;
		if (queued)
			global_heap_orphan_next_ms = queued->release_ms;
	}
	return orphan_count;
}

//! Run the orphan pass over every heap released at least the delay before the given time, for a program whose threads
// exited and none exits later. Heaps released since are left, so the call ends however fast threads exit. The heap lock
// is taken once for each batch of heaps, in the given mode, HEAP_LOCK_*. Returns zero if it was not taken, with the
// batches before done
static NOINLINE int
heap_orphan_released(uint64_t now, uint64_t delay_ms, int lock_mode) {
	heap_t* orphan[HEAP_ORPHAN_BATCH];
	uint32_t orphan_count;
	do {
		if (!heap_lock_acquire_bounded(lock_mode))
			return 0;
		orphan_count = heap_orphan_take(orphan, now, delay_ms);
		heap_lock_release();
		if (orphan_count)
			heap_orphan_batch(orphan, orphan_count);
	} while (orphan_count == HEAP_ORPHAN_BATCH);
	return 1;
}

//! Release a heap at the given monotonic time in ms, read before the heap lock. Empty is set for a first class heap
//  holding no live block. A configured heap frees its entry, as a released heap maps no span and the spans it holds
//  carry their memory interface. It is retired while it holds spans, mapped with its own memory interface or page
//  name, which must not be handed to a thread heap. First class heaps are never orphaned and are queued apart, the
//  orphan pass would walk them on every release without counting them towards its batch. A thread heap queued for
//  the orphan delay is unlikely to be adopted soon, as when a thread pool retires idle workers and starts fewer, so
//  each release hands the pages of up to HEAP_ORPHAN_BATCH such heaps to the orphan lists for running threads to
//  reuse. The pass walks up from the oldest heap not orphaned and stops at the first heap released within the delay,
//  so it looks at most one heap past those it orphans, where walking down from the top would pass every heap released
//  within the delay, all of the queue in a burst of thread exits. This needs release times clamped to not decrease
//  towards the queue top, the latest kept apart so a release reads no line of another heap. The pass, not the
//  release, links the heaps released since it last ran up to the heap above. It only takes the heaps under the lock and
//  hands their pages over after dropping it, see heap_orphan_batch. A retired configured heap is swept first, see
//  heap_retired_sweep, so each release, by rpmalloc_heap_release, a heap switch, a thread finalize or a thread exit,
//  sweeps one. An empty configured heap is freed under the lock as a swept heap left without used blocks is, its spans
//  unmapped once the lock is dropped (see heap_free_all_take_spans)
static inline void
heap_release(heap_t* heap, uint64_t now, int empty) {
	if (heap == global_heap_default)
		return;
#if ENABLE_STATISTICS
	statistics_sub_saturating(&global_statistics.heap_count, 1);
#endif
	heap_lock_acquire();
	test_heap_lock_hold();
#if RPMALLOC_FIRST_CLASS_HEAPS
	heap_retired_work_t sweep = {0, 0, 0};
	if (global_heap_configured)
		heap_retired_sweep(&sweep);
	span_t* unmap = 0;
#endif
	if (heap->prev)
		heap->prev->next = heap->next;
	if (heap->next)
		heap->next->prev = heap->prev;
	if (global_heap_used == heap)
		global_heap_used = heap->next;
	if (global_heap_release_ms > now)
		now = global_heap_release_ms;
	global_heap_release_ms = now;
#if RPMALLOC_FIRST_CLASS_HEAPS
	if (UNEXPECTED(heap->first_class & HEAP_CONFIGURED)) {
		heap_config_entry_t** link = &global_heap_config;
		while (*link && ((*link)->heap != heap))
			link = &(*link)->next;
		heap_config_entry_t* config_entry = *link;
		if (config_entry) {
			*link = config_entry->next;
			config_entry->next = global_heap_config_free;
			global_heap_config_free = config_entry;
		}
	}
#endif
	if (heap->first_class) {
		heap->owner_thread = RELEASED_HEAP_OWNER;
#if RPMALLOC_FIRST_CLASS_HEAPS
		if (UNEXPECTED(heap->first_class & HEAP_CONFIGURED)) {
			if (empty)
				unmap = heap_free_all_take_spans(heap);
			if (heap_has_spans(heap)) {
				heap->prev = 0;
				heap->next = global_heap_configured;
				if (global_heap_configured)
					global_heap_configured->prev = heap;
				global_heap_configured = heap;
				heap_queued_update(4U, 1);
			} else {
				heap->first_class = 1;
				heap->next = global_heap_queue_first_class_empty;
				global_heap_queue_first_class_empty = heap;
			}
		} else if (!empty) {
#else
		if (!empty) {
#endif
			heap->next = global_heap_queue_first_class;
			global_heap_queue_first_class = heap;
		} else {
			heap->next = global_heap_queue_first_class_empty;
			global_heap_queue_first_class_empty = heap;
		}
		heap_queued_update(2U, global_heap_queue_first_class || global_heap_queue_first_class_empty);
	} else {
		heap->release_ms = now;
		heap->next = global_heap_queue;
		global_heap_queue = heap;
		if (!global_heap_orphan_next) {
			global_heap_orphan_next = heap;
			global_heap_orphan_next_ms = now;
			global_heap_orphan_linked = heap;
		}
		heap_queued_update(1U, 1);
	}
	heap_t* orphan[HEAP_ORPHAN_BATCH];
	uint32_t orphan_count = heap_orphan_take(orphan, now, heap_orphan_delay_ms());
	heap_lock_release();
	if (orphan_count)
		heap_orphan_batch(orphan, orphan_count);
	if (UNEXPECTED(atomic_load_explicit(&global_heap_blocks_left, memory_order_relaxed)))
		heap_orphaned_flush_left(1);
	page_orphan_sweep(now);
#if RPMALLOC_FIRST_CLASS_HEAPS
	heap_retired_sweep_finish(&sweep);
	span_chain_unmap(unmap);
#endif
}

//! Count a committed free page decommitted or taken for reuse, lowering the low water mark of the decommit window
static inline void
heap_page_free_commit_dec(heap_t* heap, uint32_t page_type) {
	uint32_t count = --heap->page_free_commit_count[page_type];
	if (count < heap->page_free_low[page_type])
		heap->page_free_low[page_type] = count;
}

//! Most free pages decommitted in one batch
#define PAGE_DECOMMIT_BATCH 32

//! Decommit a batch of free pages that can be decommitted, sorted in place by address so each run of contiguous
//  pages committed up to the next takes one call, as the pages of a span freed together are mostly contiguous.
//  Returns the number of pages decommitted, the first of the sorted batch, stopping at the first refused decommit
static uint32_t
heap_page_free_decommit_batch(heap_t* heap, uint32_t page_type, page_t** batch, uint32_t count) {
	for (uint32_t ipage = 1; ipage < count; ++ipage) {
		page_t* page = batch[ipage];
		uint32_t islot = ipage;
		while (islot && ((uintptr_t)batch[islot - 1]->block_start > (uintptr_t)page->block_start)) {
			batch[islot] = batch[islot - 1];
			--islot;
		}
		batch[islot] = page;
	}
	for (uint32_t ifirst = 0; ifirst < count;) {
		page_t* first = batch[ifirst];
		size_t page_size = page_get_size(first);
		uint32_t ilast = ifirst;
		while (((ilast + 1) < count) && (batch[ilast]->commit_size == page_size) &&
		       (pointer_offset(page_memory_start(batch[ilast]), page_size) == page_memory_start(batch[ilast + 1])))
			++ilast;
		page_t* last = batch[ilast];
		void* start = page_memory_start(first);
		size_t size = (size_t)pointer_diff(pointer_offset(page_memory_start(last), last->commit_size), start);
		const rpmalloc_interface_t* memory_interface = span_memory_interface(page_get_span(first));
		if (size && (memory_interface->memory_decommit(start, size) != 0))
			return ifirst;
		for (uint32_t ipage = ifirst; ipage <= ilast; ++ipage) {
			page_set_decommitted(batch[ipage], memory_interface);
			heap_page_free_commit_dec(heap, page_type);
		}
		ifirst = ilast + 1;
	}
	return count;
}

//! Decommit the committed free pages from the given page of the free list on, up to the first decommitted page, in
//  batches, leaving them in place. Stops at a page that cannot be decommitted or a refused decommit (decommit
//  disabled, a page smaller than the commit unit, or the kernel refusing to decommit huge page mappings), as the
//  pages after it cannot be decommitted either
static void
heap_page_free_decommit_from(heap_t* heap, uint32_t page_type, page_t* page) {
	page_t* batch[PAGE_DECOMMIT_BATCH];
	while (page && !page->is_decommitted) {
		uint32_t count = 0;
		while (page && !page->is_decommitted && (count < PAGE_DECOMMIT_BATCH) && page_can_decommit(page)) {
			batch[count++] = page;
			page = page->next;
		}
		if (heap_page_free_decommit_batch(heap, page_type, batch, count) < count)
			return;
		if (page && !page->is_decommitted && !page_can_decommit(page))
			return;
	}
}

static void
heap_page_free_decommit(heap_t* heap, uint32_t page_type, uint32_t page_retain_count) {
	page_t* page = heap->page_free[page_type];
	while (page && page_retain_count) {
		page = page->next;
		--page_retain_count;
	}
	heap_page_free_decommit_from(heap, page_type, page);
}

//! Decommit up to the given number of the most recently freed pages at the head of the free list together and move
//  them to the tail, behind the committed pages. Pages a refused decommit leaves committed stay at the head
static void
heap_page_free_decommit_head_batch(heap_t* heap, uint32_t page_type, uint32_t count) {
	page_t* batch[PAGE_DECOMMIT_BATCH];
	if (count > PAGE_DECOMMIT_BATCH)
		count = PAGE_DECOMMIT_BATCH;
	uint32_t taken = 0;
	page_t* page = heap->page_free[page_type];
	while (page && (taken < count) && !page->is_decommitted && page_can_decommit(page)) {
		batch[taken++] = page;
		page = page->next;
	}
	if (!taken)
		return;
	page_t* head = page;
	page_t* tail = page ? heap->page_free_tail[page_type] : 0;
	uint32_t decommitted = heap_page_free_decommit_batch(heap, page_type, batch, taken);
	for (uint32_t ipage = 0; ipage < decommitted; ++ipage) {
		batch[ipage]->next = 0;
		if (tail)
			tail->next = batch[ipage];
		else
			head = batch[ipage];
		tail = batch[ipage];
	}
	for (uint32_t ipage = decommitted; ipage < taken; ++ipage) {
		batch[ipage]->next = head;
		head = batch[ipage];
		if (!tail)
			tail = batch[ipage];
	}
	heap->page_free[page_type] = head;
	heap->page_free_tail[page_type] = tail;
}

//! Number of processors the process can run on
static uint32_t global_cpu_count;

//! Current decommit epoch, the monotonic time in units of PAGE_DECOMMIT_DELAY_MS
static atomic_uint global_heap_active_epoch;

//! Number of heaps freeing pages in the current and the previous decommit epoch, by epoch parity
static atomic_uint global_heap_active_count[2];

//! Decommit delay of free pages in milliseconds, shortened while more heaps free pages than processors run them
static atomic_uint global_page_decommit_delay = PAGE_DECOMMIT_DELAY_MS;

//! Count the heap as freeing pages in the current decommit epoch and return the decommit delay. When the epoch moves
//  on, the number of heaps that freed pages in the ended epoch sets the delay: with more of them than processors the
//  threads wait for a processor in turn, and the free pages each keeps for its next turn sit unused. The delay is
//  then scaled down by the ratio, to at least a quarter, so those pages are decommitted while their heaps wait.
//  Heaps of idle or blocked threads free no pages and are not counted
static uint32_t
heap_page_decommit_delay(heap_t* heap, uint64_t now) {
	uint32_t epoch = (uint32_t)(now / PAGE_DECOMMIT_DELAY_MS);
	uint32_t current = atomic_load_explicit(&global_heap_active_epoch, memory_order_relaxed);
	if ((epoch != current) && atomic_compare_exchange_strong_explicit(&global_heap_active_epoch, &current, epoch,
	                                                                  memory_order_relaxed, memory_order_relaxed)) {
		uint32_t active = 0;
		if (epoch == current + 1)
			active = atomic_load_explicit(&global_heap_active_count[current & 1], memory_order_relaxed);
		atomic_store_explicit(&global_heap_active_count[epoch & 1], 0, memory_order_relaxed);
		uint32_t delay = PAGE_DECOMMIT_DELAY_MS;
		if (global_cpu_count && (active > global_cpu_count)) {
			delay = (uint32_t)(((uint64_t)PAGE_DECOMMIT_DELAY_MS * global_cpu_count) / active);
			if (delay < (PAGE_DECOMMIT_DELAY_MS / 4))
				delay = PAGE_DECOMMIT_DELAY_MS / 4;
		}
		atomic_store_explicit(&global_page_decommit_delay, delay, memory_order_relaxed);
	}
	if (heap->page_free_epoch != epoch) {
		heap->page_free_epoch = epoch;
		atomic_fetch_add_explicit(&global_heap_active_count[epoch & 1], 1, memory_order_relaxed);
	}
	return atomic_load_explicit(&global_page_decommit_delay, memory_order_relaxed);
}

//! Start time of a decommit window, the low 32 bits of the monotonic time, never zero as zero marks no window
static inline uint32_t
heap_window_ms(uint64_t now) {
	uint32_t window_ms = (uint32_t)now;
	return window_ms ? window_ms : 1;
}

#if PAGE_SHARE_DELAY_MS
static inline int
heap_can_share(const heap_t* heap);
static void
heap_page_free_share(heap_t* heap, uint32_t page_type, uint32_t page_retain_count, uint64_t now);
static void
heap_page_free_share_head(heap_t* heap, uint32_t page_type, uint32_t count, uint64_t now);
static NOINLINE void
page_shared_sweep(uint64_t now, size_t limit);
#endif

//! End the decommit window of a page type. The low water mark of the free committed page count is the number of
//  pages unused through the whole window, and those beyond the retain count are given to the shared free pages, or
//  decommitted where the heap does not share, the oldest first. A new window starts if the heap still holds more
//  than the retain count
static void
heap_page_free_window_end(heap_t* heap, uint32_t page_type, uint64_t now) {
	uint32_t retain = global_page_free_retain[page_type];
	uint32_t low = heap->page_free_low[page_type];
	if (low > retain) {
#if PAGE_SHARE_DELAY_MS
		if (heap_can_share(heap))
			heap_page_free_share(heap, page_type, heap->page_free_commit_count[page_type] - (low - retain), now);
		else
#endif
			heap_page_free_decommit(heap, page_type, heap->page_free_commit_count[page_type] - (low - retain));
	}
#if PAGE_SHARE_DELAY_MS
	page_shared_sweep(now, (size_t)PAGE_SHARE_SWEEP_SIZE);
#endif
	uint32_t count = heap->page_free_commit_count[page_type];
	heap->page_free_overflow_ms[page_type] = (count > retain) ? heap_window_ms(now) : 0;
	heap->page_free_low[page_type] = count;
}

//! Called when a page is freed with the free committed page count of its type above the retain count. The first
//  call starts a decommit window that tracks the lowest count, and when it ends after the decommit delay the pages
//  unused through the whole window are given up. A heap reusing its free pages keeps them committed, and one freeing
//  pages faster than it reuses them, as the heap of a thread whose blocks other threads free, gives them up after a
//  window. Within the window the hard limit bounds the committed free pages of a burst: a free reaching it gives up
//  a quarter of the limit of the most recently freed pages in one batch. A thread heap gives its pages to the shared
//  free pages, where they stay committed for PAGE_SHARE_DELAY_MS for any thread heap to take, so a heap freeing a
//  burst and allocating as much again right after, or another thread, reuses them rather than faulting new memory
//  in, and decommits them otherwise. The OFF policy keeps free pages committed until a collect or trim, the
//  IMMEDIATE policy decommits down to the retain count at once
static NOINLINE void
heap_page_free_overflow(heap_t* heap, uint32_t page_type) {
	if (heap->orphaning)
		return;
	uint64_t now = monotonic_time_ms();
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_collect(now);
#endif
	uint32_t policy = heap_decommit_policy(heap);
	if (UNEXPECTED(policy != RPMALLOC_DECOMMIT_DEFAULT)) {
		if (policy == RPMALLOC_DECOMMIT_IMMEDIATE)
			heap_page_free_decommit(heap, page_type, global_page_free_retain[page_type]);
		return;
	}
	uint64_t limit = (uint64_t)global_page_free_overflow[page_type] * PAGE_DECOMMIT_LIMIT_FACTOR;
	uint32_t since = heap->page_free_overflow_ms[page_type];
	uint32_t delay = heap_page_decommit_delay(heap, now);
	if (!since) {
		heap->page_free_overflow_ms[page_type] = heap_window_ms(now);
		heap->page_free_low[page_type] = heap->page_free_commit_count[page_type];
	} else if ((uint32_t)((uint32_t)now - since) >= delay) {
		heap_page_free_window_end(heap, page_type, now);
		return;
	}
	if (heap->page_free_commit_count[page_type] >= limit) {
		uint32_t batch = (uint32_t)((limit / 4) ? (limit / 4) : 1);
#if PAGE_SHARE_DELAY_MS
		if (heap_can_share(heap)) {
			heap_page_free_share_head(heap, page_type, batch, now);
			page_shared_sweep(now, (size_t)PAGE_SHARE_SWEEP_SIZE);
			return;
		}
#endif
		heap_page_free_decommit_head_batch(heap, page_type, batch);
	}
}

//! End the decommit windows of other page types than the given one that have run for the decommit delay. A window
//  is otherwise only checked when a page of its type is freed, and the free pages of a type the program stopped
//  freeing would stay committed. Called on page frees and commits of any type
static NOINLINE void
heap_page_free_overflow_other(heap_t* heap, uint32_t page_type) {
	if (heap->orphaning)
		return;
	uint64_t now = monotonic_time_ms();
	uint32_t delay = heap_page_decommit_delay(heap, now);
	for (uint32_t itype = 0; itype < 4; ++itype) {
		uint32_t since = heap->page_free_overflow_ms[itype];
		if ((itype == page_type) || !since || ((uint32_t)((uint32_t)now - since) < delay))
			continue;
		heap_page_free_window_end(heap, itype, now);
	}
}

//! Called when the heap takes a new page of the given page type from a span. Free pages of other types at or above
//  their overflow threshold cannot be reused for it, so rather than growing the committed memory by the page, free
//  pages of other types covering its size are decommitted, in one batch per type and at most down to below the
//  threshold, unless the heap has the OFF policy. Recommitting a free page of the heap does not call this, or a heap
//  cycling between page types would decommit and page fault the pages of each type every cycle. The size decommitted
//  beyond the page is kept as credit for the next commits, so a heap moving from large to small pages decommits one
//  large page per large page worth of small pages
static NOINLINE void
heap_page_commit_trim(heap_t* heap, uint32_t page_type) {
	if (heap_decommit_policy(heap) == RPMALLOC_DECOMMIT_OFF)
		return;
	uint32_t needed = global_page_units[page_type];
	if (heap->page_commit_credit >= needed) {
		heap->page_commit_credit = (uint16_t)(heap->page_commit_credit - needed);
		return;
	}
	needed -= heap->page_commit_credit;
	heap->page_commit_credit = 0;
	for (int itype = PAGE_LARGE; itype >= PAGE_SMALL; --itype) {
		if (((uint32_t)itype == page_type) || (global_page_free_overflow[itype] == 0xFFFFFFFFU))
			continue;
		uint32_t count = heap->page_free_commit_count[itype];
		if (count < global_page_free_overflow[itype])
			continue;
		uint32_t units = global_page_units[itype];
		uint32_t want = (needed + units - 1) / units;
		uint32_t excess = count - global_page_free_overflow[itype] + 1;
		heap_page_free_decommit_head_batch(heap, (uint32_t)itype, (want < excess) ? want : excess);
		uint32_t freed = (count - heap->page_free_commit_count[itype]) * units;
		if (freed >= needed) {
			heap->page_commit_credit = (uint16_t)(freed - needed);
			return;
		}
		needed -= freed;
	}
}

//! Check if free pages of another page type than the given one are held at or above their overflow threshold, or
//  commit credit is left to use
static inline int
heap_page_commit_trim_pending(heap_t* heap, uint32_t page_type) {
	for (uint32_t itype = 0; itype < 4; ++itype) {
		if ((itype != page_type) && (heap->page_free_commit_count[itype] >= global_page_free_overflow[itype]))
			return 1;
	}
	return heap->page_commit_credit != 0;
}

////////////
///
/// Orphan pages
///
//////

//! Orphan pages of each size class, linked both ways through the page next and prev pointers. A released thread heap
//  keeps its pages until a thread adopts it, so with fewer threads than released heaps, as when a thread pool retires
//  idle workers and starts others later, the free blocks of its partly used pages would stay unused while the running
//  threads take new pages. The orphan pass hands the available pages of a heap left queued for the orphan delay to
//  these lists, and a thread heap takes an orphan page of the size class before a new page. An orphan page has the
//  queued flag set in its thread free token, so a free into it never pushes it to a pending list, and is owned by the
//  orphan heap, which no thread owns, so every free into it takes the cross-thread path
static atomic_uintptr_t global_page_orphan[SIZE_CLASS_COUNT];
//! Lock of the orphan page lists
static atomic_uintptr_t global_page_orphan_lock;

static void
page_orphan_lock_acquire(void) {
	uintptr_t lock = 0;
	uint32_t spin = 0;
	while (!atomic_compare_exchange_weak_explicit(&global_page_orphan_lock, &lock, 1, memory_order_acquire,
	                                              memory_order_relaxed)) {
		lock = 0;
		wait_spin(&spin);
	}
}

static void
page_orphan_lock_release(void) {
	atomic_store_explicit(&global_page_orphan_lock, 0, memory_order_release);
}

//! Push a chain of pages, linked through the page next pointer, to the front of an orphan list. Orphan lock held
static void
page_orphan_list_push(atomic_uintptr_t* list, page_t* chain, uint8_t list_kind) {
	page_t* tail = chain;
	chain->prev = 0;
	tail->orphan_list = list_kind;
	while (tail->next) {
		tail->next->prev = tail;
		tail = tail->next;
		tail->orphan_list = list_kind;
	}
	page_t* head = (page_t*)atomic_load_explicit(list, memory_order_relaxed);
	tail->next = head;
	if (head)
		head->prev = tail;
	atomic_store_explicit(list, (uintptr_t)chain, memory_order_relaxed);
}

//! Unlink a page from an orphan list. Orphan lock held
static void
page_orphan_list_unlink(atomic_uintptr_t* list, page_t* page) {
	if (page->prev)
		page->prev->next = page->next;
	else
		atomic_store_explicit(list, (uintptr_t)page->next, memory_order_relaxed);
	if (page->next)
		page->next->prev = page->prev;
	page->next = 0;
	page->prev = 0;
	page->orphan_list = 0;
}

//! Pop the first page of an orphan list, returns 0 if the list is empty. Orphan lock held
static page_t*
page_orphan_list_pop(atomic_uintptr_t* list) {
	page_t* page = (page_t*)atomic_load_explicit(list, memory_order_relaxed);
	if (page)
		page_orphan_list_unlink(list, page);
	return page;
}

//! Empty orphan pages of each page type, the free pages of orphaned heaps and the orphan pages the sweep emptied,
//  decommitted where their span allows it. Linked both ways like the orphan lists
static atomic_uintptr_t global_page_orphan_empty[4];
//! Time (monotonic ms) of the last sweep of the orphan lists
static atomic_ullong global_page_orphan_sweep_ms;
//! Time (monotonic ms) of the last collect of the memory of exited threads. Apart from the sweeps, as a thread exit
//  sweeps too but hands over a few heaps only, and would keep the collects from handing over the others
static atomic_ullong global_page_orphan_collect_ms;

//! Memory a page without a block in use takes, its committed part, or for a page mapped committed the most of it blocks
//  were initialized in, which stays resident
static inline size_t
page_unused_size(const page_t* page) {
	if (page->commit_on_demand)
		return page->commit_size;
	size_t initialized_size = (size_t)page->block_initialized * page->block_size;
	return (initialized_size > page->touched_size) ? initialized_size : page->touched_size;
}

//! Forget the blocks of a page left without used ones, keeping count of the memory they were written in
static void
page_reset_initialized(page_t* page) {
	if (!page->commit_on_demand)
		page->touched_size = (uint32_t)page_unused_size(page);
	page->block_initialized = 0;
}

//! Move the orphan pages whose used blocks have all been freed into their thread free list to the empty orphan pages
//  of their page type and decommit them. A page of a size class no running thread takes pages of would otherwise stay
//  resident, while an empty orphan page serves any size class of its page type. No thread holds a block of a swept
//  page, so no free races its reset
static void
page_orphan_sweep_lists(void) {
	page_t* empty = 0;
	page_orphan_lock_acquire();
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		page_t* page = (page_t*)atomic_load_explicit(&global_page_orphan[iclass], memory_order_relaxed);
		while (page) {
			page_t* next = page->next;
			unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_acquire);
			if ((uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK) == page->block_used) {
				page_orphan_list_unlink(&global_page_orphan[iclass], page);
				_rpmalloc_stat_add_free(&global_heap_orphan, iclass, page->block_used);
				page->next = empty;
				empty = page;
			}
			page = next;
		}
	}
	page_orphan_lock_release();
	for (page_t* page = empty; page; page = page->next) {
		atomic_store_explicit(&page->thread_free, 0, memory_order_relaxed);
		page->block_used = 0;
		page_reset_initialized(page);
		page->local_free = 0;
		page->is_full = 0;
		page->is_free = 1;
		page->is_zero = 0;
	}
	page_orphan_empty_add(empty);
}

//! Release the physical memory of the empty orphan pages that stay committed, with decommit disabled, for a trim. The
//  pages are in no list meanwhile, a thread needing one maps new memory
static void
page_orphan_empty_trim(void) {
	page_t* chain = 0;
	page_orphan_lock_acquire();
	for (uint32_t itype = 0; itype < 4; ++itype) {
		page_t* page = (page_t*)atomic_load_explicit(&global_page_orphan_empty[itype], memory_order_relaxed);
		while (page) {
			page_t* next = page->next;
			if (!page->is_decommitted) {
				page_orphan_list_unlink(&global_page_orphan_empty[itype], page);
				page->next = chain;
				chain = page;
			}
			page = next;
		}
	}
	page_orphan_lock_release();
	for (page_t* page = chain; page; page = page->next)
		page_trim_memory(page);
	page_orphan_empty_add(chain);
}

//! Check if a sweep of the orphan pages is due by the given time of the last one, at most once per orphan delay, and
//  claim it. The current time can be older than the last sweep, as a reap takes it once for all the heaps it reaps.
//  Every call first frees the blocks left in the lists of orphaned heaps again
static int
page_orphan_sweep_due(atomic_ullong* last_ms, uint64_t now) {
	if (UNEXPECTED(atomic_load_explicit(&global_heap_blocks_left, memory_order_relaxed)))
		heap_orphaned_flush_left(0);
	unsigned long long last = atomic_load_explicit(last_ms, memory_order_relaxed);
	return (now >= last) && ((now - last) >= heap_orphan_delay_ms()) &&
	       atomic_compare_exchange_strong_explicit(last_ms, &last, now, memory_order_relaxed, memory_order_relaxed);
}

static void
page_orphan_sweep(uint64_t now) {
	if (page_orphan_sweep_due(&global_page_orphan_sweep_ms, now))
		page_orphan_sweep_lists();
}

//! Decommit the memory of exited threads that no block is left in, for the calls collecting memory: hand the pages of
//  every heap released long enough ago to the orphan lists, as only a later thread exit does otherwise, then sweep them
static void
page_orphan_collect(uint64_t now) {
	if (page_orphan_sweep_due(&global_page_orphan_collect_ms, now)) {
		uint64_t delay = heap_orphan_delay_ms();
		if (!heap_orphan_released(now, delay, HEAP_LOCK_TRY)) {
			// The heaps were not all looked at, let the next call do it rather than one a second later
			unsigned long long swept = now;
			unsigned long long due = (now > delay) ? (now - delay) : 0;
			atomic_compare_exchange_strong_explicit(&global_page_orphan_collect_ms, &swept, due, memory_order_relaxed,
			                                        memory_order_relaxed);
		}
		page_orphan_sweep_lists();
	}
}

//! Decommit a chain of free pages, linked through the page next pointer, and add them to the empty orphan pages of
//  their page type. Called without the heap lock, as a decommit is a system call
static void
page_orphan_empty_add(page_t* page) {
	while (page) {
		page_t* next = page->next;
		page_decommit_memory_pages(page);
		page->next = 0;
		page_orphan_lock_acquire();
		page_orphan_list_push(&global_page_orphan_empty[page->page_type], page, PAGE_ORPHAN_LIST_EMPTY);
		page_orphan_lock_release();
		page = next;
	}
}

#if PAGE_SHARE_DELAY_MS
//! Shared free pages of each page type: committed free pages thread heaps gave up instead of decommitting them. Any
//  thread heap takes them before it commits a decommitted free page of its own, an empty orphan page or a new page,
//  and the pages none takes for PAGE_SHARE_DELAY_MS are decommitted and added to the empty orphan pages. A list is
//  linked both ways through the page next and prev pointers, newest first, under a spin lock of its own. A shared page
//  is owned by the orphan heap and holds the time it was shared (low 32 bits of the monotonic time in ms, never zero)
//  in its block_initialized field, so a list is ordered by that time and the sweep takes from its tail
typedef struct page_shared_list_t {
	atomic_uintptr_t lock;
	page_t* head;
	page_t* tail;
	//! Each list on a cache line of its own, the threads taking and sharing pages of one type write it
	char padding[RPMALLOC_CACHE_LINE_SIZE - sizeof(atomic_uintptr_t) - 2 * sizeof(page_t*)];
} page_shared_list_t;
_Static_assert(sizeof(page_shared_list_t) == RPMALLOC_CACHE_LINE_SIZE, "Shared page list does not fill a cache line");
static RPMALLOC_CACHE_ALIGNED page_shared_list_t global_page_shared[4];
//! Set while the shared list of a page type holds pages, read without its lock. Written only when it changes, the
//  page path of every thread heap reads it
static atomic_uint global_page_shared_hint[4];

static inline void
page_shared_hint_set(uint32_t page_type, unsigned int value) {
	if (atomic_load_explicit(&global_page_shared_hint[page_type], memory_order_relaxed) != value)
		atomic_store_explicit(&global_page_shared_hint[page_type], value, memory_order_relaxed);
}
//! Time (monotonic ms) of the last sweep of the shared pages
static atomic_ullong global_page_shared_sweep_ms;
//! Number of shared pages of each type a heap takes at once, the first for its allocation and the others to its free
//  pages, so a heap refilling a burst takes the lock once per batch
static const uint32_t page_shared_take_count[4] = {8, 2, 1, 1};

//! Thread heaps with the default decommit policy share their free pages, first class heaps keep theirs
static inline int
heap_can_share(const heap_t* heap) {
	return heap->id && !heap->first_class && (heap_decommit_policy(heap) == RPMALLOC_DECOMMIT_DEFAULT);
}

static void
page_shared_lock(page_shared_list_t* list) {
	uintptr_t lock = 0;
	uint32_t spin = 0;
	while (!atomic_compare_exchange_weak_explicit(&list->lock, &lock, 1, memory_order_acquire, memory_order_relaxed)) {
		lock = 0;
		wait_spin(&spin);
	}
}

static void
page_shared_unlock(page_shared_list_t* list) {
	atomic_store_explicit(&list->lock, 0, memory_order_release);
}

static inline uint32_t
page_shared_stamp(uint64_t now) {
	uint32_t stamp = (uint32_t)now;
	return stamp ? stamp : 1;
}

//! Time in ms since the page was shared. A page another thread shared after the time was read is of age zero: the
//  difference of the 32-bit times is then just below zero, and one within a minute below zero is taken as that rather
//  than as 49 days
static inline uint32_t
page_shared_age(const page_t* page, uint32_t now_stamp) {
	uint32_t age = now_stamp - page->block_initialized;
	return (age > (0xFFFFFFFFU - 60000U)) ? 0 : age;
}

//! End the shared list of the page type at the given page, whose following pages were taken, or empty it with a null
//  page. List lock held
static inline void
page_shared_set_tail(uint32_t page_type, page_t* page) {
	page_shared_list_t* list = &global_page_shared[page_type];
	list->tail = page;
	if (page)
		page->next = 0;
	else
		list->head = 0;
	page_shared_hint_set(page_type, list->head ? 1U : 0U);
}

static void
page_shared_decommit(page_t* chain);

//! Decommit the oldest shared pages of any type while the shared pages hold more memory than the bound, see
//  PAGE_SHARE_USED_PERCENT. The bound follows the memory in use down as a program frees it, so of a program freeing
//  everything and then waiting only the minimum stays committed. Pages are taken down to an eighth below the bound, at
//  most 8MiB, so a program sharing pages at the bound decommits a batch at a time rather than on every push. The list
//  locks are taken in the order of the types, no other path holds more than one. Of pages shared at the same time the
//  largest are taken, which decommits the memory in the fewest calls
static NOINLINE void
page_shared_trim(void) {
	size_t shared = atomic_load_explicit(&global_page_memory.shared, memory_order_relaxed);
	if (shared <= (size_t)PAGE_SHARE_MIN_SIZE)
		return;
	size_t committed = atomic_load_explicit(&global_page_memory.committed, memory_order_relaxed);
	size_t bound = (((committed > shared) ? (committed - shared) : 0) / 100) * PAGE_SHARE_USED_PERCENT;
	// The minimum counts if it is set above the maximum
	if (bound > (size_t)PAGE_SHARE_MAX_SIZE)
		bound = (size_t)PAGE_SHARE_MAX_SIZE;
	if (bound < (size_t)PAGE_SHARE_MIN_SIZE)
		bound = (size_t)PAGE_SHARE_MIN_SIZE;
	if (shared <= bound)
		return;
	size_t slack = bound / 8;
	bound -= (slack < (size_t)(8 * 1024 * 1024)) ? slack : (size_t)(8 * 1024 * 1024);
	uint32_t now_stamp = page_shared_stamp(monotonic_time_ms());
	page_t* excess = 0;
	page_t* tail[4];
	for (uint32_t itype = 0; itype < 4; ++itype) {
		page_shared_lock(&global_page_shared[itype]);
		tail[itype] = global_page_shared[itype].tail;
	}
	// Another thread can have trimmed the pages while this one waited for the locks
	shared = atomic_load_explicit(&global_page_memory.shared, memory_order_relaxed);
	while (shared > bound) {
		uint32_t oldest_type = 4;
		uint32_t oldest_age = 0;
		for (uint32_t itype = 0; itype < 4; ++itype) {
			uint32_t age = tail[itype] ? page_shared_age(tail[itype], now_stamp) : 0;
			if (tail[itype] && (age >= oldest_age)) {
				oldest_type = itype;
				oldest_age = age;
			}
		}
		if (oldest_type == 4)
			break;
		page_t* page = tail[oldest_type];
		if (!excess)
			shared_decommit_begin();
		tail[oldest_type] = page->prev;
		shared = atomic_fetch_sub_explicit(&global_page_memory.shared, page->commit_size, memory_order_relaxed) -
		         page->commit_size;
		page->next = excess;
		excess = page;
	}
	for (uint32_t itype = 0; itype < 4; ++itype) {
		page_shared_set_tail(itype, tail[itype]);
		page_shared_unlock(&global_page_shared[itype]);
	}
	if (excess) {
		page_shared_decommit(excess);
		shared_decommit_end();
	}
}

//! Push a chain of pages, linked through their next and prev pointers, to the front of the shared list of the type
static void
page_shared_push(uint32_t page_type, page_t* first, page_t* last) {
	page_shared_list_t* list = &global_page_shared[page_type];
	first->prev = 0;
	size_t commit_size = last->commit_size;
	for (page_t* page = first; page != last; page = page->next)
		commit_size += page->commit_size;
	atomic_fetch_add_explicit(&global_page_memory.shared, commit_size, memory_order_relaxed);
	page_shared_lock(list);
	last->next = list->head;
	if (list->head)
		list->head->prev = last;
	else
		list->tail = last;
	list->head = first;
	page_shared_hint_set(page_type, 1);
	page_shared_unlock(list);
	page_shared_trim();
}

//! Take a committed free page out of the heap for the shared pages, counting it out of the free committed pages of
//  the heap and linking it behind the given page
static inline void
heap_page_unshare_prepare(heap_t* heap, uint32_t page_type, page_t* page, page_t* prev, uint32_t stamp) {
	heap_page_free_commit_dec(heap, page_type);
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
	heap->stats.committed_size -= page->commit_size;
#endif
	page->heap = &global_heap_orphan;
	// A page committed by a first class heap, before a thread took the heap, is counted from here
	if (UNEXPECTED(!page->commit_counted)) {
		atomic_fetch_add_explicit(&global_page_memory.committed, page->commit_size, memory_order_relaxed);
		page->commit_counted = 1;
	}
	page->gave_up_memory = 0;
	page->block_initialized = stamp;
	page->prev = prev;
}

//! Give the committed free pages of the heap from the given position of its free list on, up to its first
//  decommitted page, to the shared pages. Used at the end of a decommit window for the pages unused through it
static void
heap_page_free_share(heap_t* heap, uint32_t page_type, uint32_t page_retain_count, uint64_t now) {
	page_t* keep = 0;
	page_t* page = heap->page_free[page_type];
	while (page && page_retain_count) {
		keep = page;
		page = page->next;
		--page_retain_count;
	}
	if (!page || page->is_decommitted || !page_can_decommit(page))
		return;
	page_t* first = page;
	page_t* last = 0;
	uint32_t stamp = page_shared_stamp(now);
	while (page && !page->is_decommitted && page_can_decommit(page)) {
		heap_page_unshare_prepare(heap, page_type, page, last, stamp);
		last = page;
		page = page->next;
	}
	// The kept pages now link to the decommitted pages behind the shared ones
	if (keep)
		keep->next = page;
	else
		heap->page_free[page_type] = page;
	if (!page)
		heap->page_free_tail[page_type] = keep;
	page_shared_push(page_type, first, last);
}

//! Give up to the given number of the most recently freed committed pages at the head of the free list of the heap
//  to the shared pages. Used when a free reaches the hard limit within a decommit window
static void
heap_page_free_share_head(heap_t* heap, uint32_t page_type, uint32_t count, uint64_t now) {
	page_t* page = heap->page_free[page_type];
	if (!page || page->is_decommitted || !page_can_decommit(page))
		return;
	page_t* first = page;
	page_t* last = 0;
	uint32_t taken = 0;
	uint32_t stamp = page_shared_stamp(now);
	while (page && !page->is_decommitted && (taken < count) && page_can_decommit(page)) {
		heap_page_unshare_prepare(heap, page_type, page, last, stamp);
		last = page;
		++taken;
		page = page->next;
	}
	heap->page_free[page_type] = page;
	if (!page)
		heap->page_free_tail[page_type] = 0;
	page_shared_push(page_type, first, last);
}

//! Decommit a chain of pages taken from the shared lists, sorted by address so each run of contiguous pages takes one
//  call, and add them to the empty orphan pages of their type
static void
page_shared_decommit(page_t* chain) {
	page_t* batch[64];
	while (chain) {
		uint32_t count = 0;
		while (chain && (count < 64)) {
			batch[count++] = chain;
			chain = chain->next;
		}
		for (uint32_t ipage = 1; ipage < count; ++ipage) {
			page_t* page = batch[ipage];
			uint32_t islot = ipage;
			while (islot && ((uintptr_t)batch[islot - 1]->block_start > (uintptr_t)page->block_start)) {
				batch[islot] = batch[islot - 1];
				--islot;
			}
			batch[islot] = page;
		}
		for (uint32_t ifirst = 0; ifirst < count;) {
			page_t* first = batch[ifirst];
			size_t page_size = page_get_size(first);
			uint32_t ilast = ifirst;
			while (((ilast + 1) < count) && (batch[ilast]->commit_size == page_size) &&
			       (batch[ilast + 1]->page_type == first->page_type) &&
			       (pointer_offset(page_memory_start(batch[ilast]), page_size) == page_memory_start(batch[ilast + 1])))
				++ilast;
			page_t* last = batch[ilast];
			void* start = page_memory_start(first);
			size_t size = (size_t)pointer_diff(pointer_offset(page_memory_start(last), last->commit_size), start);
			const rpmalloc_interface_t* memory_interface = span_memory_interface(page_get_span(first));
			int decommitted = !size || (memory_interface->memory_decommit(start, size) == 0);
			page_orphan_lock_acquire();
			for (uint32_t ipage = ifirst; ipage <= ilast; ++ipage) {
				if (decommitted)
					page_set_decommitted(batch[ipage], memory_interface);
				batch[ipage]->next = 0;
				page_orphan_list_push(&global_page_orphan_empty[batch[ipage]->page_type], batch[ipage],
				                      PAGE_ORPHAN_LIST_EMPTY);
			}
			page_orphan_lock_release();
			ifirst = ilast + 1;
		}
	}
}

//! Decommit the shared pages unused for at least the given time in ms, every shared page with zero, until they took the
//  given bytes. Returns non-zero if it stopped there
static int
page_shared_decommit_unused(uint64_t now, uint32_t unused_ms, size_t limit) {
	uint32_t now_stamp = page_shared_stamp(now);
	page_t* expired = 0;
	size_t expired_size = 0;
	for (uint32_t itype = 0; itype < 4; ++itype) {
		if (!atomic_load_explicit(&global_page_shared_hint[itype], memory_order_relaxed))
			continue;
		page_shared_list_t* list = &global_page_shared[itype];
		page_shared_lock(list);
		page_t* page = list->tail;
		while (page && (expired_size < limit) && (page_shared_age(page, now_stamp) >= unused_ms)) {
			page_t* prev = page->prev;
			if (!expired)
				shared_decommit_begin();
			atomic_fetch_sub_explicit(&global_page_memory.shared, page->commit_size, memory_order_relaxed);
			expired_size += page->commit_size;
			page->next = expired;
			expired = page;
			page = prev;
		}
		page_shared_set_tail(itype, page);
		page_shared_unlock(list);
	}
	if (expired) {
		page_shared_decommit(expired);
		shared_decommit_end();
	}
	return (expired_size >= limit);
}

//! Decommit the shared pages unused for PAGE_SHARE_DELAY_MS, at most once every quarter of it. Run by the decommit
//  windows and page refills of all heaps, and by the collects, reaps and releases of heaps, so the shared pages are
//  decommitted also once the threads stop freeing pages. A sweep that decommits the limit given in bytes leaves the
//  rest to the next call, for one allocation or free not to pay for all of it. The given time can be older than the
//  last sweep, as a reap takes it once for all the heaps it reaps
static NOINLINE void
page_shared_sweep(uint64_t now, size_t limit) {
	unsigned long long last = atomic_load_explicit(&global_page_shared_sweep_ms, memory_order_relaxed);
	if ((now < last) || ((now - last) < ((PAGE_SHARE_DELAY_MS + 3) / 4)) ||
	    !atomic_compare_exchange_strong_explicit(&global_page_shared_sweep_ms, &last, now, memory_order_relaxed,
	                                             memory_order_relaxed))
		return;
	if (page_shared_decommit_unused(now, PAGE_SHARE_DELAY_MS, limit)) {
		unsigned long long swept = now;
		atomic_compare_exchange_strong_explicit(&global_page_shared_sweep_ms, &swept, last, memory_order_relaxed,
		                                        memory_order_relaxed);
	}
}

//! Sweep the shared pages from the page refill path, reading the clock only while a page is shared
static inline void
page_shared_sweep_refill(void) {
	unsigned int shared = 0;
	for (uint32_t itype = 0; itype < 4; ++itype)
		shared |= atomic_load_explicit(&global_page_shared_hint[itype], memory_order_relaxed);
	if (EXPECTED(shared == 0))
		return;
	page_shared_sweep(monotonic_time_ms(), (size_t)PAGE_SHARE_SWEEP_SIZE);
}

static void
heap_adopt_orphan_empty_page(heap_t* heap, page_t* page);

//! Take shared pages of the page type, the first as a page of the heap for the size class and the others to its free
//  pages. Returns 0 if there is none
static NOINLINE page_t*
heap_take_shared_page(heap_t* heap, uint32_t page_type, uint32_t size_class) {
	page_shared_list_t* list = &global_page_shared[page_type];
	page_shared_lock(list);
	page_t* page = list->head;
	if (page) {
		page_t* last = page;
		uint32_t taken = 1;
		while ((taken < page_shared_take_count[page_type]) && last->next) {
			last = last->next;
			++taken;
		}
		list->head = last->next;
		if (list->head)
			list->head->prev = 0;
		else
			list->tail = 0;
		last->next = 0;
		page_shared_hint_set(page_type, list->head ? 1U : 0U);
	}
	page_shared_unlock(list);
	if (!page)
		return 0;
	size_t commit_size = 0;
	for (page_t* taken = page; taken; taken = taken->next)
		commit_size += taken->commit_size;
	atomic_fetch_sub_explicit(&global_page_memory.shared, commit_size, memory_order_relaxed);
	page_t* extra = page->next;
	while (extra) {
		page_t* next = extra->next;
		extra->next = 0;
		extra->prev = 0;
		heap_adopt_orphan_empty_page(heap, extra);
		extra = next;
	}
	page->next = 0;
	page->prev = 0;
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
	heap->stats.committed_size += page->commit_size;
#endif
	heap_make_free_page_available(heap, size_class, page);
	return page;
}
#endif

//! Take the free pages of a heap the orphan pass orphans, chained in front of the given pages, for the pass to add to
//  the empty orphan pages once it is done with all its heaps. The decommit window of a heap only runs while its thread
//  frees pages, a queued heap would otherwise keep its free pages committed until a thread adopts it
static page_t*
heap_orphan_free_pages(heap_t* heap, page_t* chain) {
	for (uint32_t itype = 0; itype < 4; ++itype) {
		page_t* page = heap->page_free[itype];
		while (page) {
			page_t* next = page->next;
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
			if (!page->is_decommitted)
				heap->stats.committed_size -= page->commit_size;
#endif
			page->gave_up_memory = 0;
			page->heap = &global_heap_orphan;
			page->next = chain;
			chain = page;
			page = next;
		}
		heap->page_free[itype] = 0;
		heap->page_free_tail[itype] = 0;
		heap->page_free_commit_count[itype] = 0;
		heap->page_free_low[itype] = 0;
		heap->page_free_overflow_ms[itype] = 0;
	}
	return chain;
}

//! Size of the span regions whose orphan pages a heap takes together, so a region ends up with one heap. Handed out
//  one at a time, the pages of a released heap would spread over the heaps of the running threads, a few pages of
//  every span each. A heap spread over many spans reaches more page structures, slot table lines and page table pages
//  for the same blocks, on every allocation and free, and heaps of different threads holding pages of one slot table
//  line take the line from each other, as the owner writes the fast free key of its page whenever the page fills or
//  takes a block back. A region holds 128 small pages, whose page structures take 16KiB, or 8 medium-small or 2
//  medium-large pages. Empty orphan pages are decommitted where their span allows it, so the ones taken along and not
//  used cost no memory
#define ORPHAN_REGION_SIZE (8 * 1024 * 1024)
_Static_assert((ORPHAN_REGION_SIZE / SMALL_PAGE_SIZE) * PAGE_HEADER_SIZE <= SPAN_METADATA_COMMIT_CHUNK,
               "Page structures of an orphan region span metadata commit chunks");
_Static_assert((ORPHAN_REGION_SIZE / SMALL_PAGE_SIZE) * (1 << SPAN_SLOT_ENTRY_SHIFT) >= RPMALLOC_CACHE_LINE_SIZE,
               "Orphan region of small pages does not hold whole slot table lines");

//! Take the other orphan pages of the region of a page out of the orphan lists, the partly used ones chained in
//  front of partial and the empty ones in front of empty. The page structures of a region are in one commit chunk of
//  the span metadata, and a structure no page was initialized in is zero and in no list. Orphan lock held
static void
page_orphan_take_region(page_t* page, page_t** partial, page_t** empty) {
	uint32_t region_pages = (uint32_t)(ORPHAN_REGION_SIZE / page_get_size(page));
	if (region_pages < 2)
		return;
	span_t* span = page_get_span(page);
	uint32_t page_index = (uint32_t)((pointer_diff(page, span) - SPAN_PAGE_ARRAY_OFFSET) / PAGE_HEADER_SIZE);
	uint32_t region_first = page_index & ~(region_pages - 1);
	uint32_t first_page = span_first_page(span);
	for (uint32_t index = region_first; index < region_first + region_pages; ++index) {
		if ((index == page_index) || (index < first_page))
			continue;
		page_t* other = span_get_page(span, index);
		if (other->orphan_list == PAGE_ORPHAN_LIST_PARTIAL) {
			page_orphan_list_unlink(&global_page_orphan[other->size_class], other);
			_rpmalloc_stat_add_used(&global_heap_orphan, other->size_class, -(int32_t)other->block_used);
			other->next = *partial;
			*partial = other;
		} else if (other->orphan_list == PAGE_ORPHAN_LIST_EMPTY) {
			page_orphan_list_unlink(&global_page_orphan_empty[other->page_type], other);
			other->next = *empty;
			*empty = other;
		}
	}
}

static void
heap_adopt_orphan_page(heap_t* heap, page_t* page);

//! Put an empty orphan page in the free pages of the heap, a decommitted one behind the committed ones
static void
heap_adopt_orphan_empty_page(heap_t* heap, page_t* page) {
	page->heap = heap;
	if (!page->is_decommitted) {
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
		heap->stats.committed_size += page->commit_size;
#endif
		heap_page_free(heap, page);
		return;
	}
	page->next = 0;
	if (heap->page_free_tail[page->page_type])
		heap->page_free_tail[page->page_type]->next = page;
	else
		heap->page_free[page->page_type] = page;
	heap->page_free_tail[page->page_type] = page;
}

//! Adopt the orphan pages taken along with an orphan page, see page_orphan_take_region
static NOINLINE void
heap_adopt_orphan_region(heap_t* heap, page_t* partial, page_t* empty) {
	while (partial) {
		page_t* next = partial->next;
		heap_adopt_orphan_page(heap, partial);
		partial = next;
	}
	while (empty) {
		page_t* next = empty->next;
		heap_adopt_orphan_empty_page(heap, empty);
		empty = next;
	}
}

//! Take an empty orphan page of the page type as a page of the heap for the size class, adopting the other orphan
//  pages of its region along. Returns 0 if there is none
static NOINLINE page_t*
heap_take_orphan_empty_page(heap_t* heap, uint32_t page_type, uint32_t size_class) {
	page_t* partial = 0;
	page_t* empty = 0;
	page_orphan_lock_acquire();
	page_t* page = page_orphan_list_pop(&global_page_orphan_empty[page_type]);
	if (page)
		page_orphan_take_region(page, &partial, &empty);
	page_orphan_lock_release();
	if (!page)
		return 0;
	if (partial || empty)
		heap_adopt_orphan_region(heap, partial, empty);
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
	if (!page->is_decommitted)
		heap->stats.committed_size += page->commit_size;
#endif
	heap_make_free_page_available(heap, size_class, page);
	return page;
}

//! Hand the available pages of a released thread heap to the orphan lists. The blocks of the heap local free lists
//  count as used in their pages and are given back first, they would otherwise stay unused and keep their pages from
//  being emptied until a thread adopted the heap. A page queued to the heap pending list by a cross-thread free stays
//  with the heap, until it is taken from the list by this or another pass or by the thread adopting the heap
static void
heap_orphan_pages(heap_t* heap) {
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		block_t* block = heap->local_free[iclass];
		heap->local_free[iclass] = 0;
		while (block) {
			block_t* next = block->next;
			page_t* block_page = block_get_page(block);
			block->next = block_page->local_free;
			block_page->local_free = block;
			--block_page->block_used;
			if (block_page->is_full)
				page_full_to_available(block_page);
			block = next;
		}
		page_t* page = heap->page_available[iclass];
		if (!page)
			continue;
		page_t* keep = 0;
		page_t* keep_tail = 0;
		page_t* orphan = 0;
		page_t* orphan_tail = 0;
#if ENABLE_STATISTICS
		uint32_t orphan_used = 0;
#endif
		while (page) {
			page_t* next = page->next;
			unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
			int claimed = 0;
			test_yield_point();
			while (!claimed && !(token & (THREAD_FREE_QUEUED | THREAD_FREE_FULL)))
				claimed = atomic_compare_exchange_weak_explicit(&page->thread_free, &token, token | THREAD_FREE_QUEUED,
				                                                memory_order_acquire, memory_order_relaxed);
			page->next = 0;
			if (claimed) {
				page_set_key(page, PAGE_KEY_GENERIC);
				page->heap = &global_heap_orphan;
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
				heap->stats.committed_size -= page->commit_size;
#endif
				_rpmalloc_stat_add_used(heap, iclass, -(int32_t)page->block_used);
				_rpmalloc_heap_stat_blocks(heap, page->block_size, -(int32_t)page->block_used);
#if ENABLE_STATISTICS
				orphan_used += page->block_used;
#endif
				if (orphan_tail)
					orphan_tail->next = page;
				else
					orphan = page;
				orphan_tail = page;
			} else {
				if (keep_tail) {
					keep_tail->next = page;
					page->prev = keep_tail;
				} else {
					keep = page;
				}
				keep_tail = page;
			}
			page = next;
		}
		if (keep)
			keep->prev = keep_tail;
		heap->page_available[iclass] = keep;
		if (orphan) {
			page_orphan_lock_acquire();
			_rpmalloc_stat_add_used(&global_heap_orphan, iclass, orphan_used);
			page_orphan_list_push(&global_page_orphan[iclass], orphan, PAGE_ORPHAN_LIST_PARTIAL);
			page_orphan_lock_release();
		}
	}
}

//! Orphan a full page of an orphaned heap that a thread frees blocks into, the freed blocks becoming its thread free
//  list. The pages that were full when the heap was released are in none of its lists, and the blocks freed into them
//  would otherwise wait in the heap level list until a thread adopted the heap. The heap lock keeps the heap from being
//  adopted meanwhile. It is waited for, as a block left in the list of the heap would keep the page, handed to the
//  orphan lists by a later free, from ever being emptied, but not past the bound of heap_lock_acquire_bounded. It is
//  taken once for each page, by the first free into it. The page can have left the heap since its heap was read:
//  another thread orphaned it, a running heap took it, which needs only the orphan lock, and flagged it full again. It
//  is then a page of that heap in use by its thread, while the heap it came from is still orphaned, so the heap of the
//  page is checked again with the lock held, under which no page leaves an orphaned heap. Returns DONE if orphaned.
//  KEPT if the page stays with the heap, as it was queued to the pending list of the heap before it was full, and BUSY
//  if the lock was not taken. The blocks left in the list of the heap are then freed again later, see
//  heap_orphaned_flush_left. LEFT if the page is no longer full or no longer a page of the heap, orphaned by another
//  thread or taken back by its heap since the full flag was read. ADOPTED if a thread adopted the heap since the
//  orphaned state was read, which can release it to be orphaned again before the push, or if another pass is on the
//  heap
static int
page_orphan_full(page_t* page, heap_t* heap, block_t* head, block_t** tail_link, uint32_t count) {
	test_orphan_full_delay();
	// Without the lock the page can still leave the heap. It only returns once a thread adopted the heap
	if (UNEXPECTED(!heap_lock_acquire_bounded(HEAP_LOCK_WAIT_FREE)))
		return (page->heap != heap) ? PAGE_ORPHAN_FULL_LEFT : PAGE_ORPHAN_FULL_BUSY;
	int orphaned = PAGE_ORPHAN_FULL_KEPT;
	// Read before the heap of the page: a pass ends without the lock, and changed the heap of the pages before
	uint32_t state = atomic_load_explicit(&heap->orphaned, memory_order_acquire);
	if (UNEXPECTED(page->heap != heap)) {
		orphaned = PAGE_ORPHAN_FULL_LEFT;
	} else if (state != HEAP_ORPHANED) {
		orphaned = PAGE_ORPHAN_FULL_ADOPTED;
	} else if (!heap->first_class) {
		unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
		uint64_t list = page_block_to_thread_free_list(page, page_block_offset(page, head), count) | THREAD_FREE_QUEUED;
		*tail_link = 0;
		while ((token & THREAD_FREE_FULL) && !(token & THREAD_FREE_QUEUED) && !orphaned) {
			if (atomic_compare_exchange_weak_explicit(&page->thread_free, &token, list, memory_order_acq_rel,
			                                          memory_order_relaxed))
				orphaned = PAGE_ORPHAN_FULL_DONE;
		}
		if (!(token & THREAD_FREE_FULL))
			orphaned = PAGE_ORPHAN_FULL_LEFT;
		if (orphaned == PAGE_ORPHAN_FULL_DONE) {
			page->heap = &global_heap_orphan;
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
			heap->stats.committed_size -= page->commit_size;
#endif
			_rpmalloc_stat_add_used(heap, page->size_class, -(int32_t)page->block_used);
			_rpmalloc_heap_stat_blocks(heap, page->block_size, -(int32_t)page->block_used);
			page_orphan_lock_acquire();
			_rpmalloc_stat_add_used(&global_heap_orphan, page->size_class, page->block_used);
			page->next = 0;
			page_orphan_list_push(&global_page_orphan[page->size_class], page, PAGE_ORPHAN_LIST_PARTIAL);
			page_orphan_lock_release();
		}
	}
	heap_lock_release();
	return orphaned;
}

//! Free the blocks in the heap level thread free lists of an orphaned heap again, as the threads that pushed them would
//  now that the heap is orphaned: the first block of each full page hands the page to the orphan lists. Run by the
//  orphan pass once the heap is flagged orphaned and by the threads pushing a block to the lists after that, see
//  heap_put_thread_free_block. A thread adopting the heap meanwhile takes the blocks left in the lists, each list is
//  taken at once, and a block of a page that stays with the heap goes back to its list. Does nothing on a thread
//  holding the heap lock, which cannot hand over a page
static NOINLINE uint32_t
heap_orphaned_flush_list(heap_t* heap, uint32_t page_type) {
	uint32_t taken = 0;
	if (!atomic_load_explicit(&heap->thread_free[page_type], memory_order_seq_cst))
		return taken;
	block_t* block = (block_t*)atomic_exchange_explicit(&heap->thread_free[page_type], 0, memory_order_acquire);
	while (block) {
		page_t* page = block_get_page(block);
		block_t* first = block;
		block_t* last = block;
		uint32_t count = 1;
		block = block->next;
		while (block && (block_get_page(block) == page)) {
			last = block;
			block = block->next;
			++count;
		}
		taken += count;
		page_put_thread_free_chain(page, first, &last->next, count);
	}
#if ENABLE_LEAK_DETECTION
	atomic_fetch_sub_explicit(&heap->thread_free_count, taken, memory_order_relaxed);
#endif
	return taken;
}

static void
heap_orphaned_flush_thread_free(heap_t* heap) {
	if (UNEXPECTED(heap_lock_is_held()))
		return;
	for (uint32_t itype = 0; itype < 4; ++itype)
		(void)heap_orphaned_flush_list(heap, itype);
}

//! Free the blocks a free pushed to the list of a heap orphaned meanwhile again, given the head of the list before the
//  push. The list is taken whole, so the free that pushed the first block of it sees to the others: that was before the
//  pass flagged the heap, which then takes the list, or that free does what this one would. Blocks pushed while the
//  pass was on the heap can be millions, too many for each free to go through
static NOINLINE void
heap_orphaned_push_flush(heap_t* heap, uint32_t page_type, uintptr_t prev_head) {
	if (prev_head)
		return;
	if (heap_lock_is_held()) {
		heap_blocks_left_set();
		return;
	}
	uint32_t taken = heap_orphaned_flush_list(heap, page_type);
	(void)sizeof(taken);
	test_free_flushed(taken);
}

//! Free the blocks again that frees left in the lists of orphaned heaps as the heap lock was held for too long, and
//  hand over the pages they queued to orphaned heaps, see heap_push_pending_page. A heap release waits for the lock, it
//  can be the last call into the allocator. The calls collecting unused memory end up here too and only try it, but for
//  the frees they do again, the first of which waits as any free does, and leave the rest to the next call if another
//  thread holds it. The flag is cleared before the lists are read, a free setting it meanwhile has its blocks found now
//  or by the next call. The heaps are taken from the queue a few at a time with the lock held and flushed without it.
//  Meanwhile threads adopt heaps, which moves the ones below up in the queue, and take their blocks themselves. A heap
//  with pages queued goes through the orphan pass again
static NOINLINE void
heap_orphaned_flush_left(int wait) {
	heap_t* left[32];
	heap_t* queued[32];
	uint32_t walked = 0;
	uint32_t adopted = 0;
	uint32_t left_count;
	uint32_t queued_count;
	int first = 1;
	do {
		if (wait) {
			heap_lock_acquire();
		} else if (!heap_lock_try_acquire()) {
			heap_blocks_left_set();
			return;
		}
		if (first)
			(void)atomic_exchange_explicit(&global_heap_blocks_left, 0, memory_order_acquire);
		else
			walked -= ((global_heap_adopted - adopted) < walked) ? (global_heap_adopted - adopted) : walked;
		first = 0;
		adopted = global_heap_adopted;
		left_count = 0;
		queued_count = 0;
		uint32_t index = 0;
		for (heap_t* heap = global_heap_queue; heap && ((left_count + queued_count) < 32); heap = heap->next, ++index) {
			if ((index < walked) || (atomic_load_explicit(&heap->orphaned, memory_order_acquire) != HEAP_ORPHANED))
				continue;
			if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed)) {
				atomic_store_explicit(&heap->orphaned, HEAP_ORPHANING, memory_order_relaxed);
				queued[queued_count++] = heap;
			} else if (heap_has_thread_free(heap)) {
				left[left_count++] = heap;
			}
		}
		walked = index;
		heap_lock_release();
		for (uint32_t iheap = 0; iheap < left_count; ++iheap)
			heap_orphaned_flush_thread_free(left[iheap]);
		if (queued_count)
			heap_orphan_batch(queued, queued_count);
	} while ((left_count + queued_count) == 32);
}

//! Hand the pages of released heaps the orphan pass took from the queue to the orphan lists. The heap lock is not held,
//  as this collects the blocks other threads freed into the heaps since, millions if a thread exited and another freed
//  what it had allocated, and every thread start and exit waits for the lock. The heaps stay in the queue, where the
//  HEAP_ORPHANING state keeps other threads from adopting them. The pass ends with one store and never takes the lock,
//  as the calls collecting unused memory run it and must not wait for the lock. Then the blocks other threads pushed to
//  their thread free lists after they were collected are freed again. A page a free queued to its heap while the pages
//  were handed over stayed with the heap. It is taken from the pending list and handed over after them, or left to
//  heap_orphaned_flush_left if it came later still
static NOINLINE void
heap_orphan_batch(heap_t** heap, uint32_t count) {
	page_t* orphan_free = 0;
	for (uint32_t iheap = 0; iheap < count; ++iheap) {
		heap[iheap]->orphaning = 1;
		if (atomic_load_explicit(&heap[iheap]->page_pending, memory_order_relaxed))
			heap_collect_pending_pages(heap[iheap]);
		heap_collect_thread_free(heap[iheap]);
		test_orphan_pass_hold();
		heap_orphan_pages(heap[iheap]);
		if (UNEXPECTED(atomic_load_explicit(&heap[iheap]->page_pending, memory_order_relaxed) != 0)) {
			heap_collect_pending_pages(heap[iheap]);
			heap_orphan_pages(heap[iheap]);
		}
		orphan_free = heap_orphan_free_pages(heap[iheap], orphan_free);
	}
	test_orphan_flag_hold();
	for (uint32_t iheap = 0; iheap < count; ++iheap) {
		heap[iheap]->orphaning = 0;
		atomic_store_explicit(&heap[iheap]->orphaned, HEAP_ORPHANED, memory_order_seq_cst);
	}
	for (uint32_t iheap = 0; iheap < count; ++iheap) {
		heap_orphaned_flush_thread_free(heap[iheap]);
		if (UNEXPECTED(atomic_load_explicit(&heap[iheap]->page_pending, memory_order_seq_cst) != 0))
			heap_blocks_left_set();
	}
	page_orphan_empty_add(orphan_free);
}

//! Make an orphan page taken from the orphan list of its size class an available page of the heap. The queued flag
//  is cleared last, with release ordering, so a free that queues the page again reads the new heap and pushes the
//  page to its pending list
static void
heap_adopt_orphan_page(heap_t* heap, page_t* page) {
	uint32_t size_class = page->size_class;
	_rpmalloc_stat_add_used(heap, size_class, page->block_used);
	_rpmalloc_heap_stat_blocks(heap, page->block_size, page->block_used);
	page->heap = heap;
	page->is_full = 0;
#if RPMALLOC_FIRST_CLASS_HEAPS
	page->heap_first_class = 0;
#endif
#if RPMALLOC_HEAP_STATISTICS && ENABLE_DECOMMIT
	heap->stats.committed_size += page->commit_size;
#endif
	page_t* head = heap->page_available[size_class];
	page->next = head;
	page->prev = head ? head->prev : page;
	if (head)
		head->prev = page;
	heap->page_available[size_class] = page;
	page_set_key(page, page_owner_key(page, heap));
	unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
	test_yield_point();
	while (!atomic_compare_exchange_weak_explicit(&page->thread_free, &token, token & ~THREAD_FREE_QUEUED,
	                                              memory_order_release, memory_order_relaxed))
		;
}

//! Take an orphan page of the size class as an available page of the heap, adopting the other orphan pages of its
//  region along. It is adopted last, so it heads the available list of the size class. Returns 0 if there is none
static NOINLINE page_t*
heap_take_orphan_page(heap_t* heap, uint32_t size_class) {
	page_t* partial = 0;
	page_t* empty = 0;
	page_orphan_lock_acquire();
	page_t* page = page_orphan_list_pop(&global_page_orphan[size_class]);
	if (page) {
		_rpmalloc_stat_add_used(&global_heap_orphan, size_class, -(int32_t)page->block_used);
		page_orphan_take_region(page, &partial, &empty);
	}
	page_orphan_lock_release();
	if (!page)
		return 0;
	if (partial || empty)
		heap_adopt_orphan_region(heap, partial, empty);
	heap_adopt_orphan_page(heap, page);
	return page;
}

//! Trim the memory a released heap holds. Until a thread adopts the heap, or the orphan pass takes its pages after the
//  orphan delay, nothing reuses that memory or runs the decommit window, so a heap passed along by many short lived
//  threads would keep it all. The empty medium-large and large pages kept as the last available page of their size
//  class are retired, and the free pages of those types are decommitted to below the overflow threshold. Small and
//  medium-small pages are cheap to keep and costly to fault back in, they are left to the decommit window, which
//  keeps running across heap owners
static void
heap_release_free_pages(heap_t* heap) {
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		page_t* page = heap->page_available[iclass];
		if (!page || page->next || page->block_used || (page->page_type < PAGE_MEDIUM_LARGE) ||
		    (atomic_load_explicit(&page->thread_free, memory_order_relaxed) & THREAD_FREE_QUEUED))
			continue;
		heap->page_available[iclass] = 0;
		page->is_free = 1;
		page->is_zero = 0;
		page->next = heap->page_free[page->page_type];
		heap->page_free[page->page_type] = page;
		if (!page->next)
			heap->page_free_tail[page->page_type] = page;
		++heap->page_free_commit_count[page->page_type];
	}
	for (uint32_t itype = PAGE_MEDIUM_LARGE; itype <= PAGE_LARGE; ++itype) {
		heap->page_free_overflow_ms[itype] = 0;
		if (heap->page_free_commit_count[itype] >= global_page_free_overflow[itype])
			heap_page_free_decommit(heap, itype, global_page_free_overflow[itype] - 1);
	}
}

//! Release a heap, by its exiting thread or as a first class heap, for reuse by another thread. With released heaps
//  of the same or a higher adoption priority already queued, thread heaps being adopted before first class heaps, the
//  heap is likely to stay unused for a while and is trimmed right away. Otherwise a thread is likely to adopt it
//  shortly, so the trim is left to the adopter rather than delaying the release while threads wait for a heap. The
//  queued hint is read without the heap lock, which the release takes once: a heap released meanwhile only changes
//  whether this one is trimmed now or by its adopter. A first class heap holding no live block is queued to be handed
//  out as a pristine heap is, and one with its own memory interface has its spans unmapped through it by the release,
//  as it would otherwise be retired with them. One still holding live blocks counts them for the sweeps of retired
//  heaps, decommits its free pages and is always trimmed now, no adopter would trim it. The releasing thread marks the
//  heap used until it is queued, where another thread can take it
static void
heap_release_trim(heap_t* heap) {
	uint64_t now = monotonic_time_ms();
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_collect(now);
#endif
#if PAGE_SHARE_DELAY_MS
	page_shared_sweep(now, SIZE_MAX);
#endif
	HEAP_USE_ENTER(heap);
	if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
		heap_collect_pending_pages(heap);
	// The heap can be one an exited thread filled, and the blocks freed since wait for a refill. Threads that start and
	// exit without one, each taking the heap last released, would keep it from the orphan pass and so all its memory
	if (!heap->first_class && UNEXPECTED(heap_has_thread_free(heap)))
		heap_collect_thread_free(heap);
	int empty = heap->first_class ? !heap_has_live_blocks(heap) : 0;
	unsigned int queued_mask = heap->first_class ? 3U : 1U;
	int queued = (atomic_load_explicit(&global_heap_queued, memory_order_relaxed) & queued_mask) != 0;
#if RPMALLOC_FIRST_CLASS_HEAPS
	if (UNEXPECTED(heap->first_class & HEAP_CONFIGURED)) {
		if (!empty) {
			heap->retired_used = heap_retire_pages(heap);
			heap_release_free_pages(heap);
		}
	} else if (queued) {
#else
	if (queued) {
#endif
		heap_release_free_pages(heap);
	} else {
		heap->release_trim = 1;
	}
	HEAP_USE_LEAVE(heap);
	heap_release(heap, now, empty);
#if PAGE_SHARE_DELAY_MS
	// The pages decommitted by the release lowered the bound of the shared pages
	page_shared_trim();
#endif
}

#if ENABLE_CACHE_COLORING
//! Start the blocks of a medium page a cache color offset past the page start. Medium size classes are multiples of
//  1KiB and medium pages are aligned to their size, so without the offset every medium block starts at one of four
//  offsets within a memory page. The block headers and the first lines that calloc and memset write of the medium
//  blocks of all pages and threads then compete for four of the 64 sets of a 32KiB 8-way L1 data cache, shared by the
//  hardware threads of a core. The color, a multiple of PAGE_COLOR_STEP below PAGE_COLOR_STEP * PAGE_COLOR_COUNT, is
//  taken from a hash of the page address, so a page takes the same color each time it takes a size class. It uses the
//  space past the last block, or the last block of a page of at least PAGE_COLOR_DROP_MIN_BLOCKS blocks, which covers
//  any color as medium blocks are larger. A page of fewer blocks only takes a color within the space past its last
//  block. Small pages, whose block sizes mostly spread over the sets, and large pages of a few large blocks are not
//  colored
static void
page_set_cache_color(page_t* page) {
	void* memory = page_memory_start(page);
	page->block_start = memory;
	if ((page->page_type != PAGE_MEDIUM_SMALL) && (page->page_type != PAGE_MEDIUM_LARGE))
		return;
	uint32_t block_size = page->block_size;
	uint32_t space = (uint32_t)(page_get_size(page) - ((size_t)page->block_count * block_size));
	uint32_t hash = (uint32_t)(((uintptr_t)memory >> MEDIUM_SMALL_PAGE_SIZE_SHIFT) * 2654435761U);
	uint32_t color = ((hash >> 16) & (PAGE_COLOR_COUNT - 1)) * PAGE_COLOR_STEP;
	if (color > space) {
		if (page->block_count >= PAGE_COLOR_DROP_MIN_BLOCKS) {
			rpmalloc_assert(block_size > ((PAGE_COLOR_COUNT - 1) * PAGE_COLOR_STEP), "Medium block smaller than a color");
			--page->block_count;
		} else {
			uint32_t color_limit = space & ~(uint32_t)(PAGE_COLOR_STEP - 1);
			color = (color_limit != 0) ? (color % (color_limit + PAGE_COLOR_STEP)) : 0;
		}
	}
	page->block_start = pointer_offset(memory, color);
}
#endif

static inline void
heap_make_free_page_available(heap_t* heap, uint32_t size_class, page_t* page) {
	if (UNEXPECTED(!page->commit_on_demand))
		page->touched_size = (uint32_t)page_unused_size(page);
	page->size_class = (uint16_t)size_class;
	page->block_size = global_size_class[size_class].block_size;
	page->block_count = global_size_class[size_class].block_count;
	atomic_store_explicit(&page->has_realigned, 0, memory_order_relaxed);
#if ENABLE_CACHE_COLORING
	page_set_cache_color(page);
#endif
	page->block_used = 0;
	page->block_initialized = 0;
	page->local_free = 0;
	page->is_full = 0;
	page->is_free = 0;
	page->local_reuse = 0;
	page->remote_fed = 0;
#if RPMALLOC_FIRST_CLASS_HEAPS
	page->heap_first_class = (heap->first_class != 0);
#endif
	page->heap = heap;
	page_set_key(page, page_owner_key(page, heap));
	page_t* head = heap->page_available[size_class];
	page->next = head;
	page->prev = head ? head->prev : page;
	atomic_store_explicit(&page->thread_free, 0, memory_order_release);
	if (head)
		head->prev = page;
	heap->page_available[size_class] = page;
#if defined(MADV_FREE_REUSE)
	// Memory released with MADV_FREE_REUSABLE must be marked for reuse before it is written again
	if (UNEXPECTED(page->is_purged)) {
		page->is_purged = 0;
		os_mpurge_reuse(page_memory_start(page), page->commit_size);
	}
#endif
	page_commit_memory_pages(page);
}

//! Map a new span for the given page type, kept out of line from the page paths as it maps memory. A span committing
//  on demand commits its header, slot table and first page structures before anything writes the header, the huge
//  page advice included, which writes it to fault it in as a huge page
static NOINLINE span_t*
heap_map_span(heap_t* heap, page_type_t page_type) {
	size_t offset = 0;
	size_t mapped_size = 0;
	const char* page_name = 0;
	const rpmalloc_interface_t* memory_interface = heap_memory_interface(heap, &page_name);
	int commit_on_demand = memory_interface_commit_on_demand(memory_interface);
	span_t* span = span_map(memory_interface, SPAN_SIZE, &offset, &mapped_size, commit_on_demand, 0);
#if RPMALLOC_HEAP_STATISTICS
	heap->stats.mapped_size += mapped_size;
#endif
	if (EXPECTED(span != 0)) {
		rpmalloc_assert(!((uintptr_t)span & (SPAN_SIZE - 1)),
		                "memory_map returned a block not aligned to the span size");
		_rpmalloc_stat_inc_span_map(heap, page_type);
		uint32_t page_count = 0;
		uint32_t page_size = 0;
		if (page_type == PAGE_SMALL) {
			page_count = SPAN_SIZE / SMALL_PAGE_SIZE;
			page_size = SMALL_PAGE_SIZE;
		} else if (page_type == PAGE_MEDIUM_SMALL) {
			page_count = SPAN_SIZE / MEDIUM_SMALL_PAGE_SIZE;
			page_size = MEDIUM_SMALL_PAGE_SIZE;
		} else if (page_type == PAGE_MEDIUM_LARGE) {
			page_count = SPAN_SIZE / MEDIUM_LARGE_PAGE_SIZE;
			page_size = MEDIUM_LARGE_PAGE_SIZE;
		} else {
			page_count = SPAN_SIZE / LARGE_PAGE_SIZE;
			page_size = LARGE_PAGE_SIZE;
		}
#if ENABLE_DECOMMIT
		if (commit_on_demand) {
			if (memory_interface->memory_commit(span, SPAN_METADATA_COMMIT_INITIAL) != 0) {
				memory_interface->memory_unmap(span, offset, mapped_size);
				return 0;
			}
		}
#endif
		if (memory_interface->memory_map == os_mmap)
			thp_advise(span, SPAN_SIZE, page_type);
		span_set_memory_interface(span, SPAN_SIZE, memory_interface, page_name);
		span->commit_on_demand = (uint32_t)commit_on_demand;
		uint32_t commit_shift = 0;
		while (((size_t)1 << commit_shift) < global_config.page_size)
			++commit_shift;
		span->commit_shift = commit_shift;
		span->metadata_commit = SPAN_METADATA_COMMIT_INITIAL;
#if RPMALLOC_HEAP_STATISTICS
#if ENABLE_DECOMMIT
		heap->stats.committed_size += SPAN_METADATA_COMMIT_INITIAL;
#else
		heap->stats.committed_size += mapped_size;
#endif
#endif
		span->heap = heap;
		span->page_type = page_type;
		span->page_count = page_count;
		span->page_size = page_size;
		span->offset = (uint32_t)offset;
		span->mapped_size = mapped_size;
		span->page_initialized = span_first_page(span);

		heap->span_partial[page_type] = span;
	}

	return span;
}

//! Get the partially initialized span of the page type, or map a new one
static inline span_t*
heap_get_span(heap_t* heap, page_type_t page_type) {
	if (EXPECTED(heap->span_partial[page_type] != 0))
		return heap->span_partial[page_type];
	return heap_map_span(heap, page_type);
}

static page_t*
heap_get_page(heap_t* heap, uint32_t size_class);

static void
block_deallocate(block_t* block);

//! Check if other threads freed blocks into full pages of the heap, of any page type. Reads the cache line of the
//  heap other threads write
static inline int
heap_has_thread_free(heap_t* heap) {
	uintptr_t pending = atomic_load_explicit(&heap->thread_free[PAGE_SMALL], memory_order_relaxed) |
	                    atomic_load_explicit(&heap->thread_free[PAGE_MEDIUM_SMALL], memory_order_relaxed) |
	                    atomic_load_explicit(&heap->thread_free[PAGE_MEDIUM_LARGE], memory_order_relaxed) |
	                    atomic_load_explicit(&heap->thread_free[PAGE_LARGE], memory_order_relaxed);
	return (pending != 0);
}

//! Taking a new page, from a span or the empty orphan pages, decommits free pages of other page types the heap cannot
//  reuse for it and ends the decommit windows of the other page types that have run their delay
static inline void
heap_page_commit_check(heap_t* heap, uint32_t page_type) {
	if (heap_page_commit_trim_pending(heap, page_type))
		heap_page_commit_trim(heap, page_type);
	if (heap_page_free_overflow_other_pending(heap, page_type))
		heap_page_free_overflow_other(heap, page_type);
}

//! Give a thread without a heap, not yet initialized or with its heap idle, its heap and retry. If the initialization
//  fails (huge pages of the configuration kept by a finalize not available) or the heap block cannot be mapped, the
//  thread keeps the fallback heap and the allocation fails. Out of line so the page path keeps no registers for it
static NOINLINE page_t*
heap_get_page_thread_init(uint32_t size_class) {
	rpmalloc_initialize(0);
	heap_t* heap = get_thread_heap();
	if (UNEXPECTED(heap->id == 0))
		return 0;
	return heap_get_page(heap, size_class);
}
//! Collect the blocks other threads freed into full pages of the heap, of every page type. The pages become
//  available again, or free once all their blocks are freed. Each run of blocks of one page, as a free chain pushes
//  them, goes to the page free list at once. Blocks of a page the heap gave to the orphan lists after the free found
//  it full are freed into their page again. Not for the free path: these local frees can free pages and run the
//  decommit of free pages
static NOINLINE void
heap_collect_thread_free(heap_t* heap) {
	for (uint32_t itype = 0; itype < 4; ++itype) {
		if (!atomic_load_explicit(&heap->thread_free[itype], memory_order_relaxed))
			continue;
		block_t* block = (block_t*)atomic_exchange_explicit(&heap->thread_free[itype], 0, memory_order_acquire);
		page_t* block_page = block ? block_get_page(block) : 0;
#if ENABLE_LEAK_DETECTION
		size_t taken = 0;
#endif
		while (block) {
			block_t* last = block;
			block_t* next_block = block->next;
			page_t* next_page = 0;
			uint32_t count = 1;
			while (next_block) {
				next_page = block_get_page(next_block);
				if (next_page != block_page)
					break;
				last = next_block;
				next_block = next_block->next;
				++count;
			}
#if ENABLE_LEAK_DETECTION
			taken += count;
#endif
			if (EXPECTED(block_page->heap == heap))
				page_put_thread_free_run(block_page, block, last, count);
			else
				page_put_thread_free_chain(block_page, block, &last->next, count);
			block = next_block;
			block_page = next_page;
		}
#if ENABLE_LEAK_DETECTION
		atomic_fetch_sub_explicit(&heap->thread_free_count, taken, memory_order_relaxed);
#endif
	}
}

static void
heap_collect_size_class(heap_t* heap, uint32_t size_class);

//! Check if the last available page of a size class holds no block in use: the blocks it counts as used are all in the
//  heap local free list of the class, which holds blocks of a single page, or were freed into it by other threads. A
//  queued page is retired from the pending list instead. Walks the list, of at most the blocks of a page, unless the
//  page was found in use with the same list and count before
static int
heap_available_page_unused(heap_t* heap, uint32_t size_class) {
	page_t* page = heap->page_available[size_class];
	if (!page || page->next)
		return 0;
	unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
	if (token & THREAD_FREE_QUEUED)
		return 0;
	// The blocks counted as used that must be in the heap free list
	uint32_t used_count = page->block_used - (uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK);
	block_t* head = heap->local_free[size_class];
	if (!head || (block_get_page(head) != page))
		return (used_count == 0);
	if ((page->in_use_head == head) && (page->in_use_count == used_count))
		return 0;
	uint32_t free_count = 0;
	for (block_t* block = head; block && (free_count <= used_count); block = block->next)
		++free_count;
	if (free_count == used_count)
		return 1;
	page->in_use_head = head;
	page->in_use_count = used_count;
	return 0;
}

//! Retire an unused page kept as the last available page of another size class of the page type, before the heap
//  commits memory in a page of the given class. A program using one block size after another, as one processing buffers
//  of a size at a time, would otherwise keep a page for every class, up to 192MiB in large pages. Done once the unused
//  pages take more than PAGE_UNUSED_RETAIN pages of memory. A page commits its memory as its blocks are first used, so
//  the size classes of a program allocating and freeing a few blocks at a time of many sizes keep their pages, which
//  have little committed, instead of taking them from each other over and over. The page with the least committed is
//  picked for the given class to take, as it can end up holding one long lived block and keep its memory for as long,
//  and the one with the most if the caller decommits it. A class that took a page of late is in use, and keeps its page
//  while there is one of another class. Classes in use would otherwise take each other's page over and over, on every
//  allocation, while the page of a class no longer used is left unused. Once every page is of such a class they all
//  count as not used again. Taking a free page does not count: a class using a block now and then would keep its page
//  with little committed, and full pages end up with one long lived block each. The small and medium-small page types
//  keep theirs, their pages are small. Returns nonzero if a page was retired, the head of the free pages of the type
static NOINLINE int
heap_retire_unused_page(heap_t* heap, page_type_t page_type, uint32_t size_class, int decommit) {
	const int large = (page_type == PAGE_LARGE);
	const uint32_t first_class =
	    SMALL_SIZE_CLASS_COUNT + MEDIUM_SMALL_SIZE_CLASS_COUNT + (large ? MEDIUM_LARGE_SIZE_CLASS_COUNT : 0);
	const uint32_t class_count = large ? LARGE_SIZE_CLASS_COUNT : MEDIUM_LARGE_SIZE_CLASS_COUNT;
	const size_t retain_size = (size_t)PAGE_UNUSED_RETAIN * (large ? LARGE_PAGE_SIZE : MEDIUM_LARGE_PAGE_SIZE);
	// Most often the pages would not take that much even if all were unused
	size_t kept_size = 0;
	for (uint32_t iclass = first_class; iclass < (first_class + class_count); ++iclass) {
		page_t* page = heap->page_available[iclass];
		if (page && !page->next && (iclass != size_class))
			kept_size += page_unused_size(page);
	}
	if (EXPECTED(kept_size <= retain_size))
		return 0;
	uint32_t takers = heap->unused_class_taker[large];
	size_t unused_size = 0;
	// Of the classes that took no page of late, and of those that did. A page to decommit is not taken over, there all
	// count as the first
	uint32_t retire_class[2] = {0, 0};
	size_t retire_size[2] = {0, 0};
	for (uint32_t iclass = first_class; iclass < (first_class + class_count); ++iclass) {
		if ((iclass == size_class) || !heap_available_page_unused(heap, iclass))
			continue;
		size_t class_size = page_unused_size(heap->page_available[iclass]);
		uint32_t taker = decommit ? 0 : ((takers >> (iclass - first_class)) & 1);
		unused_size += class_size;
		if (!retire_class[taker] ||
		    (decommit ? (class_size > retire_size[taker]) : (class_size < retire_size[taker]))) {
			retire_class[taker] = iclass;
			retire_size[taker] = class_size;
		}
	}
	if (unused_size <= retain_size)
		return 0;
	if (!retire_class[0])
		takers = 0;
	if (!decommit)
		heap->unused_class_taker[large] = (uint16_t)(takers | (1U << (size_class - first_class)));
	heap_collect_size_class(heap, retire_class[0] ? retire_class[0] : retire_class[1]);
	return 1;
}

//! Refill path of a size class without an available page, taken regularly by any allocating thread: it flushes the
//  thread free chain and unmaps idle cached huge mappings. Pages other threads freed every used block of and blocks
//  they freed into full pages are collected here, not on every allocation slow path: their lists share the cache
//  line other threads write, and the larger size classes, whose blocks are initialized one at a time, take the slow
//  path on every allocation. Blocks of every page type are collected, so a heap that stopped allocating a page type
//  still reclaims and decommits those pages. The heap then takes, in this order, its own committed free page, an unused
//  page it kept for another size class of a medium-large or large page type, a shared free page another thread heap
//  gave up, still committed, its own decommitted free page, a partly used orphan page, whose free blocks would
//  otherwise stay unused, an empty orphan page and a new page from its spans. Its own free pages come before the
//  orphan pages, which take the orphan lock and pull in page structures other threads wrote
static page_t*
heap_get_page_generic(heap_t* heap, uint32_t size_class) {
	page_type_t page_type = get_page_type(size_class);
	if (UNEXPECTED(global_thread.chain_count != 0))
		thread_free_chain_flush(&global_thread);
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_collect_idle();
#endif
#if PAGE_SHARE_DELAY_MS
	// Reading the clock shows for the small pages, which can be taken every few allocations
	if ((page_type != PAGE_SMALL) || !(++global_thread.small_page_count & 7))
		page_shared_sweep_refill();
#endif

	if (UNEXPECTED(atomic_load_explicit(&heap->page_pending, memory_order_relaxed) != 0)) {
		heap_collect_pending_pages(heap);
		page_t* page = heap->page_available[size_class];
		if (page)
			return page;
	}

	while (UNEXPECTED(heap_has_thread_free(heap))) {
		heap_collect_thread_free(heap);
		page_t* page = heap->page_available[size_class];
		if (page)
			return page;
	}

	page_t* page = heap->page_free[page_type];
	if ((page_type >= PAGE_MEDIUM_LARGE) && (!page || page->is_decommitted)) {
		heap_retire_unused_page(heap, page_type, size_class, 0);
		page = heap->page_free[page_type];
	}
#if PAGE_SHARE_DELAY_MS
	if ((!page || page->is_decommitted) &&
	    atomic_load_explicit(&global_page_shared_hint[page_type], memory_order_relaxed) && heap_can_share(heap)) {
		page_t* shared = heap_take_shared_page(heap, page_type, size_class);
		if (shared)
			return shared;
	}
#endif
	if (EXPECTED(page != 0)) {
		heap->page_free[page_type] = page->next;
		if (!page->next)
			heap->page_free_tail[page_type] = 0;
		int recommit = (page->is_decommitted != 0);
		if (!recommit) {
			rpmalloc_assert(heap->page_free_commit_count[page_type] > 0, "Free committed page count out of sync");
			heap_page_free_commit_dec(heap, page_type);
		}
		heap_make_free_page_available(heap, size_class, page);
		if (recommit && heap_page_free_overflow_other_pending(heap, page_type))
			heap_page_free_overflow_other(heap, page_type);
		return page;
	}
	rpmalloc_assert(heap->page_free_commit_count[page_type] == 0, "Free committed page count out of sync");

	if (UNEXPECTED(atomic_load_explicit(&global_page_orphan[size_class], memory_order_relaxed) != 0) && heap->id &&
	    !heap->first_class) {
		page_t* orphan = heap_take_orphan_page(heap, size_class);
		if (orphan)
			return orphan;
	}

	if (heap->id == 0)
		return heap_get_page_thread_init(size_class);
	++heap->activity;

	if (UNEXPECTED(atomic_load_explicit(&global_page_orphan_empty[page_type], memory_order_relaxed) != 0) &&
	    !heap->first_class) {
		page = heap_take_orphan_empty_page(heap, page_type, size_class);
		if (page) {
			heap_page_commit_check(heap, page_type);
			return page;
		}
	}

	span_t* span = heap_get_span(heap, page_type);
	if (EXPECTED(span != 0)) {
		page = span_allocate_page(span);
		if (!page)
			return 0;
		heap_make_free_page_available(page->heap, size_class, page);
		heap_page_commit_check(page->heap, page_type);
	}

	return page;
}

//! Find or allocate a page for the given size class
static page_t*
heap_get_page(heap_t* heap, uint32_t size_class) {
	page_t* page = heap->page_available[size_class];
	if (EXPECTED(page != 0))
		return page;
	return heap_get_page_generic(heap, size_class);
}

//! Pop a block from the heap local free list and prefetch the next one. Reading the link of the popped block is the
//  costliest part of an allocation, a cache miss whenever the block was freed long ago or by another thread, and the
//  prefetch lets the miss of the next allocation from the list overlap with the work of the caller in between
static inline RPMALLOC_ALLOCATOR void*
heap_pop_local_free(heap_t* heap, uint32_t size_class) {
	block_t** free_list = heap->local_free + size_class;
	block_t* block = *free_list;
	if (EXPECTED(block != 0)) {
		block_t* next = block->next;
		*free_list = next;
		block_prefetch(next);
	}
	return block;
}

//! Take the pages other threads queued on the pending list. A page whose used blocks are all in its thread free list
//  is retired, or kept as the last available page of its size class with the blocks in its local free list. The
//  other pages get their queued flag cleared, their blocks are adopted when the heap allocates from them
static NOINLINE void
heap_collect_pending_pages(heap_t* heap) {
	page_t* page = (page_t*)atomic_exchange_explicit(&heap->page_pending, 0, memory_order_acquire);
	while (page) {
		page_t* next = page->pending_next;
		unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_acquire);
		uint32_t count;
		int retire;
		do {
			test_yield_point();
			count = (uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK);
			retire = !(token & THREAD_FREE_FULL) && (count == page->block_used);
		} while (!atomic_compare_exchange_weak_explicit(&page->thread_free, &token,
		                                                retire ? 0 : (token & ~THREAD_FREE_QUEUED),
		                                                memory_order_acq_rel, memory_order_acquire));
		if (retire)
			heap_page_retire(heap, page, token, count);
		page = next;
	}
}

//! Allocate from the available pages of the size class, refilled by heap_get_page. A page with blocks left to
//  initialize fails only when committing their memory failed. Running out of a page is a flush point of the thread free
//  chain, at about one check per page of allocations, bounding how long blocks this thread freed into other heaps stay
//  hidden from their owners. Up to PAGE_FULL_RETAIN pages per call are moved to the back of the list instead of flagged
//  full, to collect frees without leaving it. A page is flagged full in its thread free token only while that holds no
//  block, else it stays available and the retry adopts the blocks. The block is counted on the page heap, which differs
//  from heap when a thread without a heap is given one, so the allocation and its free count on the same heap
static NOINLINE CODE_ALIGNED RPMALLOC_ALLOCATOR void*
heap_allocate_block_small_to_large(heap_t* heap, uint32_t size_class, size_t zero_size) {
	page_t* page;
	uint32_t retain = PAGE_FULL_RETAIN;
	while ((page = heap_get_page(heap, size_class)) != 0) {
		void* block = page_allocate_block(page, zero_size);
		if (EXPECTED(block != 0)) {
			_rpmalloc_stat_inc_alloc(page->heap, size_class);
			_rpmalloc_heap_stat_blocks(page->heap, page->block_size, 1);
			return block;
		}
#if ENABLE_DECOMMIT
		if (UNEXPECTED(page->block_initialized != page->block_count))
			return 0;
#endif
		if (UNEXPECTED(global_thread.chain_count != 0))
			thread_free_chain_flush(&global_thread);
		heap = page->heap;
		if (retain && page->next && page->local_reuse && !page->remote_fed) {
			--retain;
			page_available_rotate(heap, page);
		} else {
			unsigned long long empty =
			    atomic_load_explicit(&page->thread_free, memory_order_relaxed) & THREAD_FREE_QUEUED;
			if (atomic_compare_exchange_strong_explicit(&page->thread_free, &empty, empty | THREAD_FREE_FULL,
			                                            memory_order_acq_rel, memory_order_relaxed))
				page_available_to_full(page);
		}
	}
	return 0;
}

//! Modes of heap_map_block_huge: from a cached or a new mapping, only from a cached one, or without reporting a failed
//  map or commit, for a caller that then asks for less
#define HUGE_MAP_DEFAULT 0
#define HUGE_MAP_CACHE_ONLY 1
#define HUGE_MAP_QUIET 2

//! Allocate a huge block from a cached mapping or a new mapping, or with the cache only mode from a cached mapping,
//  returning 0 if none fits. The blocks of a heap with its own memory interface or page name bypass the cache. A
//  cached mapping keeps its offset, mapped size and commit model, its tail is committed or decommitted to the size
//  the cache gave it. If that commit fails it is unmapped and, unless cache only, replaced by a fresh mapping, which
//  the cache accounted for as it does a miss. Only a fresh mapping of the OS interface committing on demand can
//  reserve address range past the block, see os_huge_reserve_size. Only the zero_size bytes that can hold old
//  content are cleared: a fresh OS interface mapping is zero filled, clearing it would fault in every page, and
//  where the OS decommit zeroes pages a cached mapping holds old content only in the pages it had committed
static NOINLINE RPMALLOC_ALLOCATOR void*
heap_map_block_huge(heap_t* heap, size_t size, size_t zero_size, int mode) {
	const int cache_only = (mode == HUGE_MAP_CACHE_ONLY);
	int advice = heap_huge_advice(heap);
	int thp = ((advice & HUGE_ADVICE_THP) != 0);
	size_t alloc_size = get_huge_aligned_size(size + HUGE_HEADER_SIZE, thp);
	size_t commit_size = alloc_size;
	size_t clear_size = zero_size;
	span_t* span = 0;
	int from_cache = 0;
	const char* page_name = 0;
	const rpmalloc_interface_t* memory_interface = heap_memory_interface(heap, &page_name);
	int configured = (memory_interface != global_memory_interface) || (page_name != 0);
	(void)sizeof(configured);
#if HUGE_CACHE_SLOT_COUNT
	if (!configured)
		span = huge_cache_pop(alloc_size, &commit_size, cache_only, advice);
	if (span) {
		from_cache = 1;
#if OS_DECOMMIT_ZEROES
		size_t dirty_size = span_huge_committed(span) - HUGE_HEADER_SIZE;
		if ((global_memory_interface->memory_map == os_mmap) && (dirty_size < clear_size))
			clear_size = dirty_size;
#endif
#if ENABLE_DECOMMIT
		size_t committed = span_huge_committed(span);
		if (commit_size > committed) {
			rpmalloc_assert(commit_size == span_huge_commit_end(span, alloc_size),
			                "Huge cache kept slack on a mapping committed up");
			void* tail = pointer_offset(span, committed);
			// Other threads can be waiting for the mapping, so this one does not wait for them with it. A failure is
			// not reported, a fresh map takes no more memory once the mapping is gone
			int failed = huge_commit(global_memory_interface, tail, commit_size - committed, 0);
			if (failed) {
				test_huge_unmap_delay();
#if ENABLE_STATISTICS
				statistics_span_unmap(span);
#endif
				global_memory_interface->memory_unmap(span, span->offset, span->mapped_size);
			}
			memory_release_end(&global_huge_cache.unmapping);
			if (failed) {
				span = 0;
				from_cache = 0;
				clear_size = zero_size;
				if (cache_only) {
					huge_cache_live_sub(commit_size, alloc_size);
					return 0;
				}
				if (commit_size > alloc_size)
					huge_cache_live_sub(commit_size - alloc_size, 0);
				commit_size = alloc_size;
			}
		} else if (commit_size < committed) {
			void* tail = pointer_offset(span, commit_size);
			test_huge_unmap_delay();
			int failed = global_memory_interface->memory_decommit(tail, committed - commit_size);
			memory_release_end(&global_huge_cache.unmapping);
			if (failed) {
				huge_cache_live_add(committed - commit_size, 0);
				commit_size = committed;
			}
		}
#endif
	}
#endif
	if (!span) {
		if (cache_only)
			return 0;
		size_t offset = 0;
		size_t mapped_size = 0;
		int commit_on_demand = memory_interface_commit_on_demand(memory_interface);
		size_t reserve_size = alloc_size;
		if (commit_on_demand && (memory_interface->memory_map == os_mmap)) {
			reserve_size = os_huge_reserve_size(alloc_size, thp);
			// A failure is not reported, the map without the range past the block may succeed
			if (reserve_size > alloc_size) {
				int error = errno;
				span = os_mmap_report(reserve_size, SPAN_SIZE, &offset, &mapped_size, 0,
				                      span_map_reserved(memory_interface, commit_on_demand));
				if (!span)
					errno = error;
			}
		}
		if (!span) {
			reserve_size = alloc_size;
			span = span_map(memory_interface, alloc_size, &offset, &mapped_size, commit_on_demand,
			                mode == HUGE_MAP_QUIET);
		}
#if ENABLE_DECOMMIT
		const int commit_flags = OS_COMMIT_RELEASE | ((mode == HUGE_MAP_QUIET) ? 0 : OS_COMMIT_REPORT);
		if (span && commit_on_demand && huge_commit(memory_interface, span, alloc_size, commit_flags)) {
			memory_interface->memory_unmap(span, offset, mapped_size);
			span = 0;
		}
#endif
		if (!span) {
#if HUGE_CACHE_SLOT_COUNT
			if (!configured)
				huge_cache_live_sub(alloc_size, alloc_size);
#endif
			return 0;
		}
		rpmalloc_assert(!((uintptr_t)span & (SPAN_SIZE - 1)),
		                "memory_map returned a block not aligned to the span size");
		_rpmalloc_stat_inc_span_map(heap, PAGE_HUGE);
		if (memory_interface->memory_map == os_mmap)
			thp_advise_huge(span, reserve_size, advice);
		span_set_memory_interface(span, mapped_size - offset, memory_interface, page_name);
		span->commit_on_demand = (uint32_t)commit_on_demand;
		span->reserved = (uint32_t)span_map_reserved(memory_interface, commit_on_demand);
		span->huge_thp = (uint32_t)thp;
		span->huge_nohuge = ((advice & HUGE_ADVICE_NOHUGE) != 0);
		span->page_size = (uint32_t)global_config.page_size;
		span->offset = (uint32_t)offset;
		span->mapped_size = mapped_size;
	}
	span->heap = heap;
	span->page_type = PAGE_HUGE;
	span->page_count = (uint32_t)(commit_size / span->page_size);
	span->page_request = (uint32_t)(alloc_size / span->page_size);
	page_t* page = span_get_huge_page(span);
	memset(page, 0, sizeof(page_t));
	page->heap = heap;
	page->is_full = 1;
	page->page_type = PAGE_HUGE;
	page->block_start = pointer_offset(span, HUGE_HEADER_SIZE);
	span_set_huge_slots(span);
	_rpmalloc_heap_stat_huge_add(heap, mapped_size, span->mapped_size);
#if ENABLE_DECOMMIT
	_rpmalloc_heap_stat_huge_add(heap, committed_size, commit_size);
#else
	_rpmalloc_heap_stat_huge_add(heap, committed_size, span->mapped_size);
#endif
	_rpmalloc_heap_stat_huge_add(heap, allocated_size, alloc_size);
#if ENABLE_STATISTICS
	statistics_add_huge_alloc(commit_size);
	atomic_fetch_add_explicit(&heap->huge_block_count, 1, memory_order_relaxed);
#endif
	if (!heap->owner_thread)
		span_huge_track(span);
#if !ENABLE_OVERRIDE
	else if (global_config.unmap_on_finalize)
		span_huge_global_add(span);
#endif
	void* ptr = pointer_offset(span, HUGE_HEADER_SIZE);
	if (clear_size && (from_cache || (memory_interface->memory_map != os_mmap)))
		memset(ptr, 0, clear_size);
	return ptr;
}

//! Huge block allocation path. A size above HUGE_BLOCK_SIZE_LIMIT fails with ENOMEM. A thread without a heap, not yet
//  initialized or with its heap idle, takes its heap first, the allocation fails if the initialization failed or the
//  heap block could not be mapped
static NOINLINE RPMALLOC_ALLOCATOR void*
heap_allocate_block_huge(heap_t* heap, size_t size, size_t zero_size) {
	if (UNEXPECTED(size > HUGE_BLOCK_SIZE_LIMIT)) {
		errno = ENOMEM;
		return 0;
	}
	if (global_thread.chain_count != 0)
		thread_free_chain_flush(&global_thread);
	if (heap->id == 0) {
		rpmalloc_initialize(0);
		heap = get_thread_heap();
		if (UNEXPECTED(heap->id == 0))
			return 0;
	}
	return heap_map_block_huge(heap, size, zero_size, HUGE_MAP_DEFAULT);
}

//! Allocate a block above the tiny sizes. A block from the heap local free list belongs to the heap, so it is
//  counted on the heap
static RPMALLOC_ALLOCATOR NOINLINE CODE_ALIGNED void*
heap_allocate_block_generic(heap_t* heap, size_t size, size_t zero_size) {
	uint32_t size_class = get_size_class(size);
	if (EXPECTED(size_class < SIZE_CLASS_COUNT)) {
		block_t* block = heap_pop_local_free(heap, size_class);
		if (EXPECTED(block != 0)) {
			_rpmalloc_stat_inc_alloc(heap, size_class);
			_rpmalloc_heap_stat_blocks(heap, global_size_class[size_class].block_size, 1);
			if (zero_size)
				memset(block, 0, zero_size);
			return block;
		}

		return heap_allocate_block_small_to_large(heap, size_class, zero_size);
	}

	return heap_allocate_block_huge(heap, size, zero_size);
}

//! Allocate a block of the given size, zeroing its first zero_size bytes: the requested size for calloc and zalloc,
//  not the whole size class block, whose bytes past the request are not part of the allocation. A tiny size missing
//  the local free list goes straight to the refill, skipping the size class computation and the local free list pop
//  of the generic path
static inline RPMALLOC_ALLOCATOR void*
heap_allocate_block(heap_t* heap, size_t size, size_t zero_size) {
	if (size <= (SMALL_GRANULARITY * 64)) {
		uint32_t size_class = get_size_class_tiny(size);
		block_t* block = heap_pop_local_free(heap, size_class);
		if (EXPECTED(block != 0)) {
			if (zero_size)
				memset(block, 0, zero_size);
			_rpmalloc_stat_inc_alloc(heap, size_class);
			_rpmalloc_heap_stat_blocks(heap, global_size_class[size_class].block_size, 1);
			return block;
		}
		return heap_allocate_block_small_to_large(heap, size_class, zero_size);
	}
	return heap_allocate_block_generic(heap, size, zero_size);
}

//! Over-allocate a huge block by the alignment and realign it, for a size above LARGE_BLOCK_SIZE_LIMIT with an
//  alignment larger than HUGE_HEADER_SIZE. The over-allocation is always a huge block, whose free path finds the block
//  start. A size above HUGE_BLOCK_SIZE_LIMIT, with any alignment, fails with ENOMEM before the alignment is added. The
//  whole request is zeroed from the block start, which covers the realigned block and leaves fresh pages and mappings
//  untouched. Out of line, so the natural alignment path does not pay for it
static NOINLINE RPMALLOC_ALLOCATOR void*
heap_allocate_block_realigned(heap_t* heap, size_t alignment, size_t size, unsigned int zero) {
	if (UNEXPECTED(size > HUGE_BLOCK_SIZE_LIMIT)) {
		errno = ENOMEM;
		return 0;
	}
	size_t align_mask = alignment - 1;
	block_t* block = heap_allocate_block(heap, size + alignment, zero ? (size + alignment) : 0);
	if ((uintptr_t)block & align_mask) {
		block = (void*)(((uintptr_t)block & ~(uintptr_t)align_mask) + alignment);
		rpmalloc_assert(block_get_page(block)->page_type == PAGE_HUGE, "Realigned block not huge");
	}
	return block;
}

//! Fail an aligned allocation or reallocation for an alignment that is not a power of two, or is RPMALLOC_MAX_ALIGNMENT
//  or more, with errno set to EINVAL. Out of line, the aligned paths only test the alignment and branch here
static NOINLINE void*
alignment_invalid(void) {
	errno = EINVAL;
	return 0;
}

//! Fail an aligned calloc whose count times size overflows, with EINVAL where the alignment is invalid as for any
//  aligned allocation, so the alignment error wins over the size error, else with ENOMEM
static NOINLINE void*
aligned_calloc_overflow(size_t alignment) {
	if ((alignment & (alignment - 1)) || (alignment >= RPMALLOC_MAX_ALIGNMENT))
		return alignment_invalid();
	errno = ENOMEM;
	return 0;
}

#if ENABLE_CACHE_COLORING
//! Allocate a block aligned to more than PAGE_COLOR_STEP whose size class is in a medium page. Medium pages start their
//  blocks a cache color offset past the page start, so their blocks are only aligned to PAGE_COLOR_STEP, and the
//  block is over-allocated by the alignment less that and realigned. The page is marked as having handed out a
//  realigned block and gets the generic fast free key, so frees into it find the block start (see
//  page_block_containing). Zeroing covers the whole over-allocation from the block start. The over-allocation may
//  take a large page, whose blocks are aligned to their size class, or a huge block, whose free path finds its start
static NOINLINE RPMALLOC_ALLOCATOR void*
heap_allocate_block_aligned_colored(heap_t* heap, size_t alignment, size_t size, unsigned int zero) {
	size_t total = size + alignment - PAGE_COLOR_STEP;
	void* block = heap_allocate_block(heap, total, zero ? total : 0);
	if (UNEXPECTED(block == 0))
		return 0;
	void* aligned_block = (void*)(((uintptr_t)block + (alignment - 1)) & ~(uintptr_t)(alignment - 1));
	if (aligned_block != block) {
		page_t* page = block_get_page(block);
		if ((page->page_type <= PAGE_LARGE) && !atomic_load_explicit(&page->has_realigned, memory_order_relaxed)) {
			atomic_store_explicit(&page->has_realigned, 1, memory_order_relaxed);
			page_set_key(page, PAGE_KEY_GENERIC);
		}
	}
	return aligned_block;
}
#endif

//! Allocate a block aligned to a power of two, zeroing the requested size if zero is set. An alignment of zero is no
//  alignment, one that is not a power of two fails with EINVAL, as does one of RPMALLOC_MAX_ALIGNMENT or more, before
//  the size is checked. The size rounded up to a multiple of the alignment, and at least the alignment, selects a class
//  whose block size is a multiple of it: up to 1KiB every multiple of the granularity is a class, above that each
//  power of two range has classes at multiples of a quarter of its lower bound, so a multiple of a larger alignment
//  within the range is a class. Blocks are packed from a page start aligned to the page size, which is at least the
//  block size, so the block is aligned without over-allocating and its page keeps the fast free path. Medium pages
//  start their blocks a cache color offset past the page start, aligned to PAGE_COLOR_STEP, and a larger alignment of
//  a size in a medium page takes heap_allocate_block_aligned_colored instead. A huge block starts HUGE_HEADER_SIZE
//  past its span aligned mapping, aligned for any alignment up to that. Larger alignments of huge sizes, and sizes
//  above HUGE_BLOCK_SIZE_LIMIT, which the rounding up could wrap around, go to heap_allocate_block_realigned
static RPMALLOC_ALLOCATOR void*
heap_allocate_block_aligned(heap_t* heap, size_t alignment, size_t size, unsigned int zero) {
	if (UNEXPECTED(alignment & (alignment - 1)))
		return alignment_invalid();
	if (alignment <= SMALL_GRANULARITY)
		return heap_allocate_block(heap, size, zero ? size : 0);
	if (UNEXPECTED(alignment >= RPMALLOC_MAX_ALIGNMENT))
		return alignment_invalid();

	if ((size <= LARGE_BLOCK_SIZE_LIMIT) || ((alignment <= HUGE_HEADER_SIZE) && (size <= HUGE_BLOCK_SIZE_LIMIT))) {
		size_t align_mask = alignment - 1;
		size_t aligned_size = (size + align_mask) & ~align_mask;
		if (aligned_size < alignment)
			aligned_size = alignment;
#if ENABLE_CACHE_COLORING
		if (UNEXPECTED((alignment > PAGE_COLOR_STEP) && (aligned_size > SMALL_BLOCK_SIZE_LIMIT) &&
		               (aligned_size <= MEDIUM_LARGE_BLOCK_SIZE_LIMIT)))
			return heap_allocate_block_aligned_colored(heap, alignment, size, zero);
#endif
		block_t* block = heap_allocate_block(heap, aligned_size, zero ? size : 0);
		rpmalloc_assert(!((uintptr_t)block & align_mask), "Natural block alignment internal failure");
		return block;
	}
	return heap_allocate_block_realigned(heap, alignment, size, zero);
}

//! Grow a huge block in place within the address range of its mapping, which a reused cached mapping or a mapping
//  reserved up to a multiple of the span size can have. The committed slack is used first, then the pages up to the
//  committed end of the new size are committed, see span_huge_commit_end. Returns 0 if the rounded size is not larger
//  or past the mapping, the commit fails, which is reported only if asked for, or the mapping is from before a
//  reinitialization with another page size.
static void*
span_huge_grow(span_t* span, size_t size, int report_fail) {
	(void)sizeof(report_fail);
	size_t alloc_size = get_huge_aligned_size(size + HUGE_HEADER_SIZE, (int)span->huge_thp);
	size_t old_request = (size_t)span->page_request * span->page_size;
	size_t old_committed = span_huge_committed(span);
	if ((alloc_size <= old_request) || (alloc_size > ((size_t)span->mapped_size - span->offset)) ||
	    (span->page_size != global_config.page_size))
		return 0;
	size_t committed = old_committed;
	size_t commit_end = span_huge_commit_end(span, alloc_size);
	if (commit_end > old_committed) {
#if ENABLE_DECOMMIT
		void* tail = pointer_offset(span, old_committed);
		if (span->commit_on_demand &&
		    huge_commit(span_memory_interface(span), tail, commit_end - old_committed,
		                OS_COMMIT_RELEASE | (report_fail ? OS_COMMIT_REPORT : 0)))
			return 0;
#endif
		committed = commit_end;
		span->page_count = (uint32_t)(commit_end / span->page_size);
	}
	span->page_request = (uint32_t)(alloc_size / span->page_size);
#if HUGE_CACHE_SLOT_COUNT
	if (!span->configured)
		huge_cache_live_add(committed - old_committed, alloc_size - old_request);
#else
	(void)sizeof(committed);
	(void)sizeof(old_request);
#endif
#if ENABLE_STATISTICS
	statistics_add_huge_alloc(committed - old_committed);
#endif
#if ENABLE_DECOMMIT
	_rpmalloc_span_stat_huge_add(span, committed_size, committed - old_committed);
#endif
	_rpmalloc_span_stat_huge_add(span, allocated_size, alloc_size - old_request);
	return pointer_offset(span, HUGE_HEADER_SIZE);
}

//! Shrink a huge block in place to a smaller huge size. The committed pages beyond twice the new size are
//  decommitted, keeping the slack a reused cached mapping keeps, from the committed end of that size, see
//  span_huge_commit_end. Returns 0 if the rounded size is not smaller or the mapping is from before a reinitialization
//  with another page size.
static void*
span_huge_shrink(span_t* span, size_t size) {
	size_t alloc_size = get_huge_aligned_size(size + HUGE_HEADER_SIZE, (int)span->huge_thp);
	size_t old_request = (size_t)span->page_request * span->page_size;
	size_t old_committed = span_huge_committed(span);
	if ((alloc_size >= old_request) || (span->page_size != global_config.page_size))
		return 0;
	size_t committed = old_committed;
#if ENABLE_DECOMMIT
	size_t slack_end = span_huge_commit_end(span, alloc_size * 2);
	if (span->commit_on_demand && (old_committed > slack_end)) {
		void* tail = pointer_offset(span, slack_end);
		if (span_memory_interface(span)->memory_decommit(tail, old_committed - slack_end) == 0) {
			committed = slack_end;
			span->page_count = (uint32_t)(slack_end / span->page_size);
		}
	}
#endif
	span->page_request = (uint32_t)(alloc_size / span->page_size);
#if HUGE_CACHE_SLOT_COUNT
	if (!span->configured)
		huge_cache_live_sub(old_committed - committed, old_request - alloc_size);
#else
	(void)sizeof(committed);
	(void)sizeof(old_request);
#endif
#if ENABLE_STATISTICS
	statistics_sub_saturating(&global_statistics.huge_alloc, old_committed - committed);
#endif
#if ENABLE_DECOMMIT
	_rpmalloc_span_stat_huge_sub(span, committed_size, old_committed - committed);
#endif
	_rpmalloc_span_stat_huge_sub(span, allocated_size, old_request - alloc_size);
	return pointer_offset(span, HUGE_HEADER_SIZE);
}

#if defined(__linux__) && defined(MREMAP_MAYMOVE) && defined(MREMAP_FIXED)
#define ENABLE_HUGE_REMAP 1
#else
#define ENABLE_HUGE_REMAP 0
#endif

#if ENABLE_HUGE_REMAP
//! Check if the kernel can have unmapped the target of a move that failed with the given error, called once the checks
//  span_huge_remap makes before the move have passed. Only a program changing the mapping during the reallocation still
//  gets EFAULT or EAGAIN, and a signal can interrupt the move of pages the kernel merged. Out of memory is mostly the
//  limit on the number of mappings, which the kernel checks before it unmaps the target from Linux 5.2, and after
//  before
static NOINLINE int
os_remap_target_lost(int error) {
	if (error != ENOMEM)
		return (error == EFAULT) || (error == EAGAIN) || (error == EINTR);
	struct utsname name;
	if (uname(&name))
		return 1;
	unsigned int version[2] = {0, 0};
	const char* release = name.release;
	for (int ipart = 0; ipart < 2; ++ipart) {
		for (; (*release >= '0') && (*release <= '9'); ++release)
			version[ipart] = (version[ipart] * 10) + (unsigned int)(*release - '0');
		if (*release == '.')
			++release;
	}
	return (version[0] < 5) || ((version[0] == 5) && (version[1] < 2));
}

#if RPMALLOC_TEST_YIELD_POINTS
//! Error the next move of a huge block fails with, set by the tests. Where the target can be gone, another thread is
//  taken to have mapped a page there since, whose address is stored
atomic_int rpmalloc_test_remap_error;
_Atomic(void*) rpmalloc_test_remap_page;

static int
test_remap_fail(void* target, size_t size) {
	int error = atomic_exchange_explicit(&rpmalloc_test_remap_error, 0, memory_order_relaxed);
	if (!error)
		return 0;
	if (os_remap_target_lost(error)) {
		munmap(target, size);
		void* page = mmap(target, global_config.page_size, PROT_READ | PROT_WRITE,
		                  MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
		atomic_store_explicit(&rpmalloc_test_remap_page, page, memory_order_relaxed);
	}
	errno = error;
	return 1;
}
#else
#define test_remap_fail(target, size) 0
#endif

//! Grow a huge block by moving its mapping into a new, larger span aligned reservation with mremap. The kernel moves
//  the page table entries, so the moved range is neither copied nor faulted in again. Only plain mappings of the
//  default OS interface are moved: not huge page (hugetlb) mappings, which have stricter remap rules, not spans of a
//  configured heap, and not reserve-only mappings, whose committed and reserved parts are separate mappings mremap
//  cannot move as one. A failed target map is not reported, as the caller falls back to allocate, copy and free, whose
//  map reports a failure that fails the reallocation. A tracked span is relinked in the huge span list of its first
//  class heap, which only the thread using the heap changes, as it does the block. A span in the global huge span
//  list leaves it for the move and is added again after, as another thread freeing a neighbour in the list would
//  write into the old mapping. The moved pages stay committed, only the grown range is committed.
//  Up to Linux 6.16 a move to a given address unmaps what is there before it checks the mapping to move. When it then
//  fails, the target can neither be unmapped, as another thread can have mapped memory there since, nor be known to
//  be gone, as later kernels check first and keep it. Mappings the kernel refuses are not rare: a program call on part
//  of a block, as madvise with MADV_DONTFORK or MADV_DONTDUMP, mlock or mprotect, splits its mapping, and a locked one
//  can be at the lock limit. So the block is first grown by as much in place, for which the kernel makes the same
//  checks while the target is still held, and only fails with ENOMEM once they passed, mostly as other memory follows
//  the block. If the range is free the block has grown without a move. Returns the block, or 0 if it cannot be remapped
static void*
span_huge_remap(span_t* span, size_t size) {
	if ((global_memory_interface->memory_map != os_mmap) || os_huge_pages || span->offset || span->configured ||
	    span->reserved)
		return 0;
	size_t alloc_size = get_huge_aligned_size(size + HUGE_HEADER_SIZE, (int)span->huge_thp);
	size_t old_mapped_size = span->mapped_size;
	if (alloc_size <= old_mapped_size)
		return 0;
	const int caller_errno = errno;
	size_t offset = 0;
	size_t mapped_size = 0;
	size_t reserve_size = os_commit_on_demand() ? os_huge_reserve_size(alloc_size, (int)span->huge_thp) : alloc_size;
	void* target = os_mmap_report(reserve_size, SPAN_SIZE, &offset, &mapped_size, 0, 0);
	if (!target) {
		errno = caller_errno;
		return 0;
	}
#if !ENABLE_OVERRIDE
	int global_tracked = 0;
#endif
	void* moved = mremap(span, old_mapped_size, mapped_size, 0);
	if (moved == span) {
		// The map of the target stays counted, for the grown mapping
		(void)munmap(target, mapped_size);
	} else {
		if (errno != ENOMEM) {
			os_munmap(target, offset, mapped_size);
			errno = caller_errno;
			return 0;
		}
#if !ENABLE_OVERRIDE
		global_tracked = span_get_huge_page(span)->is_global_tracked;
		if (global_tracked)
			span_huge_global_remove(span);
#endif
		if (!test_remap_fail(target, mapped_size))
			moved = mremap(span, old_mapped_size, mapped_size, MREMAP_MAYMOVE | MREMAP_FIXED, target);
		if (moved != target) {
			// A target that can be gone is left alone, at worst its address range stays mapped
			if (!os_remap_target_lost(errno))
				os_munmap(target, offset, mapped_size);
#if ENABLE_STATISTICS
			else
				statistics_sub_saturating(&global_statistics.page_mapped, mapped_size / global_config.page_size);
#endif
#if !ENABLE_OVERRIDE
			if (global_tracked)
				span_huge_global_add(span);
#endif
			errno = caller_errno;
			return 0;
		}
	}
	errno = caller_errno;
	span = moved;
	// The slot table entries and the page hold addresses in the old mapping
	page_t* page = span_get_huge_page(span);
	page->block_start = pointer_offset(span, HUGE_HEADER_SIZE);
	span_set_huge_slots(span);
	if (page->is_tracked) {
		HEAP_USE_ENTER(span->heap);
		if (page->prev)
			page_get_span(page->prev)->next = span;
		else
			span->heap->span_huge = span;
		if (span->next)
			span_get_huge_page(span->next)->prev = page;
		HEAP_USE_LEAVE(span->heap);
	}
#if !ENABLE_OVERRIDE
	else if (global_tracked)
		span_huge_global_add(span);
#endif
	size_t old_committed = span_huge_committed(span);
#if ENABLE_DECOMMIT
	if (os_commit_on_demand())
		global_memory_interface->memory_commit(pointer_offset(span, old_committed), alloc_size - old_committed);
#endif
	size_t old_request = (size_t)span->page_request * span->page_size;
#if ENABLE_STATISTICS
	// mremap released the old mapping, account for it as os_munmap does
	statistics_sub_saturating(&global_statistics.page_mapped, old_mapped_size / global_config.page_size);
	statistics_sub_saturating(&global_statistics.huge_alloc, old_committed);
#endif
	span->page_count = (uint32_t)(alloc_size / span->page_size);
	span->page_request = span->page_count;
	span->mapped_size = mapped_size;
	size_t new_committed = span_huge_committed(span);
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_live_add(new_committed - old_committed, new_committed - old_request);
#else
	(void)sizeof(old_request);
#endif
#if ENABLE_STATISTICS
	statistics_add_huge_alloc(new_committed);
#endif
#if RPMALLOC_HEAP_STATISTICS
	_rpmalloc_span_stat_huge_add(span, mapped_size, mapped_size - old_mapped_size);
	_rpmalloc_span_stat_huge_add(span, committed_size, new_committed - old_committed);
	_rpmalloc_span_stat_huge_add(span, allocated_size, new_committed - old_request);
#else
	(void)sizeof(old_committed);
	(void)sizeof(new_committed);
#endif
	return pointer_offset(span, HUGE_HEADER_SIZE);
}
#endif

//! Reallocate a block to at least size bytes, an old_size of zero meaning the usable size from the block pointer. A
//  block that fits is kept without trying to save memory and returned from its block start, moving the content of a
//  block realigned within its huge mapping there. A huge block fits a size that stays huge, up to its capacity from the
//  block start, and below half the capacity is shrunk in place, or moved if realigned within its mapping or the shrink
//  fails. With RPMALLOC_GROW_OR_FAIL a huge block fits any size up to its capacity and is shrunk in place below half of
//  it also to a size that is no longer huge, a realigned block once moved to its block start, keeping the block if the
//  shrink fails. It grows only in place, also to a size that is no longer huge, and a size that needs a new block
//  returns 0. A realigned huge block kept at its block start has only its content up to the new size moved there, so a
//  shrink does not fault in the whole old block. A size above HUGE_BLOCK_SIZE_LIMIT fails with ENOMEM. A growth by at
//  most 37.5% allocates 37.5% over the old size, so repeated small growths do not move the block every time. A huge
//  block at its block start then grows in place, else into a cached mapping or by a remap, before the fallback to
//  allocate, copy and free. A cached mapping is committed, so the copy faults in no page, while a remap faults in the
//  grown range: with small pages that costs several times the copy for any growth, with transparent huge pages about as
//  much only when the block at least doubles, so a smaller growth of such a block is remapped first
static NOINLINE void*
heap_reallocate_block(heap_t* heap, void* block, size_t size, size_t old_size, unsigned int flags) {
	if (block) {
		page_t* page = block_get_page(block);
		if (EXPECTED(page->page_type <= PAGE_LARGE)) {
			// A realigned block of an aligned allocation has the space from the pointer to the end of its block
			size_t usable_size = page->block_size;
			if (UNEXPECTED(atomic_load_explicit(&page->has_realigned, memory_order_relaxed)))
				usable_size = page->block_size - (page_block_offset(page, block) % page->block_size);
			if (usable_size >= size)
				return block;
			if (!old_size)
				old_size = usable_size;
		} else {
			span_t* span = block_get_span(block);
			void* block_start = pointer_offset(span, HUGE_HEADER_SIZE);
			size_t capacity = ((size_t)span->page_size * (size_t)span->page_request) - HUGE_HEADER_SIZE;
			if (!old_size)
				old_size = capacity - (size_t)pointer_diff(block, block_start);
			if (size <= capacity) {
				int grow_or_fail = !!(flags & RPMALLOC_GROW_OR_FAIL);
				int shrink = (size < (capacity / 2));
				if (grow_or_fail || ((size > LARGE_BLOCK_SIZE_LIMIT) && (!shrink || (block == block_start)))) {
					if ((block_start != block) && !(flags & RPMALLOC_NO_PRESERVE))
						memmove(block_start, block, (old_size < size) ? old_size : size);
					void* kept_block = shrink ? span_huge_shrink(span, size) : block_start;
					if (kept_block || grow_or_fail)
						return block_start;
				}
			}
		}
	} else {
		old_size = 0;
	}

	if (UNEXPECTED(size > HUGE_BLOCK_SIZE_LIMIT)) {
		errno = ENOMEM;
		return 0;
	}

	size_t lower_bound = old_size + (old_size >> 2) + (old_size >> 3);
	size_t new_size = (size > lower_bound) ? size : ((size > old_size) ? lower_bound : size);
	void* new_block = 0;
	// Growing in place, a remap and a map of more than the size can fail before what then succeeds, and set errno
	const int huge = (new_size > LARGE_BLOCK_SIZE_LIMIT);
	const int error = huge ? errno : 0;
	if (block && (new_size > old_size) && (huge || (flags & RPMALLOC_GROW_OR_FAIL))) {
		span_t* span = block_get_span(block);
		if ((span->page_type == PAGE_HUGE) && (block == pointer_offset(span, HUGE_HEADER_SIZE))) {
			// A failed commit is only reported if there is no other way to go on
			const int grow_only = ((flags & RPMALLOC_GROW_OR_FAIL) != 0);
			void* grown_block = span_huge_grow(span, new_size, grow_only && (size == new_size));
			if (!grown_block && (size < new_size))
				grown_block = span_huge_grow(span, size, grow_only);
			if (!grown_block && (flags & RPMALLOC_GROW_OR_FAIL))
				return 0;
#if HUGE_CACHE_SLOT_COUNT
			int prefer_cache = 1;
#if ENABLE_HUGE_REMAP
			if (span->huge_thp && ((new_size - old_size) < old_size))
				prefer_cache = 0;
#endif
			// An uninitialized thread holds the fallback heap, the allocation below initializes the thread
			if (!grown_block && prefer_cache && heap->id)
				new_block = heap_map_block_huge(heap, new_size, 0, HUGE_MAP_CACHE_ONLY);
#endif
#if ENABLE_HUGE_REMAP
			if (!grown_block && !new_block)
				grown_block = span_huge_remap(span, new_size);
#endif
			if (grown_block) {
				if (huge)
					errno = error;
				return grown_block;
			}
		}
	}
	if (flags & RPMALLOC_GROW_OR_FAIL)
		return 0;
	if (!new_block && (new_size > size) && huge) {
		// There can be room for the size but not for the extra for further growth. A thread without a heap, growing a
		// block of another thread, asks for the size only
		if (EXPECTED((new_size <= HUGE_BLOCK_SIZE_LIMIT) && heap->id)) {
			if (global_thread.chain_count != 0)
				thread_free_chain_flush(&global_thread);
			new_block = heap_map_block_huge(heap, new_size, 0, HUGE_MAP_QUIET);
		}
		if (UNEXPECTED(!new_block))
			new_size = size;
	}
	void* old_block = block;
	block = new_block ? new_block : heap_allocate_block(heap, new_size, 0);
	if (block && huge)
		errno = error;
	if (block && old_block) {
		if (!(flags & RPMALLOC_NO_PRESERVE))
			memcpy(block, old_block, old_size < new_size ? old_size : new_size);
		block_deallocate(old_block);
	}

	return block;
}

//! Reallocate a block with RPMALLOC_GROW_OR_FAIL to at least size bytes aligned to alignment, without allocating. A
//  block that fits and is aligned is kept, a huge block shrunk in place from its pointer below half its usable size. A
//  huge block with an alignment up to HUGE_HEADER_SIZE takes the in place huge block paths of the unaligned
//  reallocation, which returns its block start, HUGE_HEADER_SIZE past a span aligned mapping, or 0. Otherwise returns
//  0, setting ENOMEM for a size above HUGE_BLOCK_SIZE_LIMIT as the allocation would. Out of line, so the aligned
//  reallocation saves no more registers for it
static NOINLINE void*
heap_reallocate_block_aligned_in_place(heap_t* heap, void* block, size_t alignment, size_t size, size_t old_size,
                                       unsigned int flags) {
	if (block) {
		size_t usable_size = block_usable_size(block);
		span_t* span = block_get_span(block);
		if ((usable_size >= size) && !((uintptr_t)block & (alignment - 1))) {
			if ((size < (usable_size / 2)) && (span->page_type == PAGE_HUGE))
				span_huge_shrink(span, size + (size_t)pointer_diff(block, pointer_offset(span, HUGE_HEADER_SIZE)));
			return block;
		}
		if ((alignment <= HUGE_HEADER_SIZE) && (span->page_type == PAGE_HUGE))
			return heap_reallocate_block(heap, block, size, old_size, flags);
	}
	if (size > HUGE_BLOCK_SIZE_LIMIT)
		errno = ENOMEM;
	return 0;
}

//! Reallocate a block to at least size bytes aligned to alignment, which is checked as heap_allocate_block_aligned
//  does, zero for no alignment. A block that fits and is aligned is kept while the size is at least half its usable
//  size. Sizes above the large block limit with an alignment up to HUGE_HEADER_SIZE take the unaligned reallocation and
//  its in place huge block paths: every block it returns for such a size is a huge block start, HUGE_HEADER_SIZE past
//  a span aligned mapping. RPMALLOC_GROW_OR_FAIL takes heap_reallocate_block_aligned_in_place
static void*
heap_reallocate_block_aligned(heap_t* heap, void* block, size_t alignment, size_t size, size_t old_size,
                              unsigned int flags) {
	if (UNEXPECTED((alignment & (alignment - 1)) || (alignment >= RPMALLOC_MAX_ALIGNMENT)))
		return alignment_invalid();
	if (alignment <= SMALL_GRANULARITY)
		return heap_reallocate_block(heap, block, size, old_size, flags);
	if (flags & RPMALLOC_GROW_OR_FAIL)
		return heap_reallocate_block_aligned_in_place(heap, block, alignment, size, old_size, flags);
	size_t usable_size = (block ? block_usable_size(block) : 0);
	if (block && (usable_size >= size) && !((uintptr_t)block & (alignment - 1)) && (size >= (usable_size / 2)))
		return block;
	if ((size > LARGE_BLOCK_SIZE_LIMIT) && (alignment <= HUGE_HEADER_SIZE))
		return heap_reallocate_block(heap, block, size, old_size, flags);
	if (!old_size)
		old_size = usable_size;
	void* old_block = block;
	block = heap_allocate_block_aligned(heap, alignment, size, 0);
	if (EXPECTED(block != 0)) {
		if (!(flags & RPMALLOC_NO_PRESERVE) && old_block)
			memcpy(block, old_block, old_size < size ? old_size : size);
		if (EXPECTED(old_block != 0))
			block_deallocate(old_block);
	}
	return block;
}

#if RPMALLOC_FIRST_CLASS_HEAPS
//! Free page lists of each page type rebuilt by a heap reset, committed pages first
typedef struct heap_reset_list_t {
	page_t* committed;
	page_t* committed_tail;
	page_t* decommitted;
	page_t* decommitted_tail;
	uint32_t committed_count;
} heap_reset_list_t;

//! Make every initialized page of the span a free page of the heap
static void
heap_reset_span_pages(heap_t* heap, span_t* span, heap_reset_list_t* list) {
	heap_reset_list_t* type_list = list + span->page_type;
	for (uint32_t ipage = span_first_page(span); ipage < span->page_initialized; ++ipage) {
		page_t* page = span_get_page(span, ipage);
		rpmalloc_assert(page->heap == heap, "Page of a first class heap span owned by another heap");
		(void)sizeof(heap);
		page->block_used = 0;
		page_reset_initialized(page);
		page->local_free = 0;
		page->is_full = 0;
		page->is_free = 1;
		page->is_zero = 0;
		page->local_reuse = 0;
		page->remote_fed = 0;
		atomic_store_explicit(&page->thread_free, 0, memory_order_relaxed);
		page->next = 0;
		if (page->is_decommitted) {
			if (type_list->decommitted_tail)
				type_list->decommitted_tail->next = page;
			else
				type_list->decommitted = page;
			type_list->decommitted_tail = page;
		} else {
			if (type_list->committed_tail)
				type_list->committed_tail->next = page;
			else
				type_list->committed = page;
			type_list->committed_tail = page;
			++type_list->committed_count;
		}
	}
}

//! Free every block of a first class heap, keeping its spans and the committed memory of its pages. Every page the
//  heap initialized becomes a free page of its type, the committed pages first, which the next allocations reuse
//  without mapping or faulting in memory. Under the default decommit policy free pages not reused through a decommit
//  window are decommitted: a running window keeps running, so the pages used since it started stay committed, else a
//  window starts if the committed free pages exceed the retain count, and a window past the decommit delay ends. The
//  off policy keeps the free pages committed, and the immediate policy decommits those beyond the retain count at
//  once, as heap_set_decommit_policy does. The huge blocks are freed as by rpfree
static void
heap_reset(heap_t* heap) {
	uint32_t decommit_policy = heap_decommit_policy(heap);
	uint64_t now = (decommit_policy == RPMALLOC_DECOMMIT_DEFAULT) ? monotonic_time_ms() : 0;
	span_t* span = heap->span_huge;
	while (span) {
		span_t* span_next = span->next;
		span_deallocate_huge(span);
		span = span_next;
	}
	rpmalloc_assert(!heap->span_huge, "Huge span list not emptied by freeing its blocks");

	heap_reset_list_t list[4];
	memset(list, 0, sizeof(list));
	for (int itype = 0; itype < 4; ++itype) {
		for (span = heap->span_partial[itype]; span; span = span->next)
			heap_reset_span_pages(heap, span, list);
	}
	for (span = heap->span_full; span; span = span->next)
		heap_reset_span_pages(heap, span, list);

	for (int itype = 0; itype < 4; ++itype) {
		heap_reset_list_t* type_list = list + itype;
		page_t* head = type_list->committed;
		page_t* tail = type_list->committed_tail;
		if (tail)
			tail->next = type_list->decommitted;
		else
			head = type_list->decommitted;
		if (type_list->decommitted_tail)
			tail = type_list->decommitted_tail;
		heap->page_free[itype] = head;
		heap->page_free_tail[itype] = tail;
		uint32_t count = type_list->committed_count;
		heap->page_free_commit_count[itype] = count;
		if (decommit_policy != RPMALLOC_DECOMMIT_DEFAULT) {
			heap->page_free_overflow_ms[itype] = 0;
			if ((decommit_policy == RPMALLOC_DECOMMIT_IMMEDIATE) && (count > global_page_free_retain[itype]))
				heap_page_free_decommit(heap, (uint32_t)itype, global_page_free_retain[itype]);
			heap->page_free_low[itype] = heap->page_free_commit_count[itype];
		} else if (heap->page_free_overflow_ms[itype]) {
			if (heap->page_free_low[itype] > count)
				heap->page_free_low[itype] = count;
		} else {
			heap->page_free_low[itype] = count;
			if (count > global_page_free_retain[itype])
				heap->page_free_overflow_ms[itype] = heap_window_ms(now);
		}
		atomic_store_explicit(&heap->thread_free[itype], 0, memory_order_relaxed);
	}
#if ENABLE_LEAK_DETECTION
	atomic_store_explicit(&heap->thread_free_count, 0, memory_order_relaxed);
#endif
	if (decommit_policy == RPMALLOC_DECOMMIT_DEFAULT) {
		uint32_t delay = heap_page_decommit_delay(heap, now);
		for (uint32_t itype = 0; itype < 4; ++itype) {
			uint32_t since = heap->page_free_overflow_ms[itype];
			if (since && ((uint32_t)((uint32_t)now - since) >= delay))
				heap_page_free_window_end(heap, itype, now);
		}
	}
	atomic_store_explicit(&heap->page_pending, 0, memory_order_relaxed);
	memset(heap->local_free, 0, sizeof(heap->local_free));
	memset(heap->page_available, 0, sizeof(heap->page_available));
#if RPMALLOC_HEAP_STATISTICS
	heap->stats.allocated_size = 0;
#endif
#if ENABLE_STATISTICS
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		heap->size_use[iclass].free_total += heap->size_use[iclass].alloc_current;
		heap->size_use[iclass].alloc_current = 0;
	}
#endif
}
#endif

//! Free every block of the heap by unmapping its spans and the huge blocks it tracks, bypassing the huge block
//  cache. The huge blocks of a heap that is or was the heap of a thread are not tracked, they stay live and are
//  subtracted from the heap statistics when freed, so its huge block counters are not reset
static void
heap_free_all(heap_t* heap) {
	for (int itype = 0; itype < 4; ++itype) {
		span_t* span = heap->span_partial[itype];
		while (span) {
			span_t* span_next = span->next;
#if ENABLE_STATISTICS
			statistics_span_unmap(span);
#endif
			span_memory_interface(span)->memory_unmap(span, span->offset, span->mapped_size);
			span = span_next;
		}
		heap->span_partial[itype] = 0;
		heap->page_free[itype] = 0;
		heap->page_free_tail[itype] = 0;
		heap->page_free_commit_count[itype] = 0;
		heap->page_free_overflow_ms[itype] = 0;
		atomic_store_explicit(&heap->thread_free[itype], 0, memory_order_release);
	}
#if ENABLE_LEAK_DETECTION
	atomic_store_explicit(&heap->thread_free_count, 0, memory_order_relaxed);
#endif
	atomic_store_explicit(&heap->page_pending, 0, memory_order_release);
	heap->page_commit_credit = 0;
	span_t* span = heap->span_full;
	while (span) {
		span_t* span_next = span->next;
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		span_memory_interface(span)->memory_unmap(span, span->offset, span->mapped_size);
		span = span_next;
	}
	heap->span_full = 0;
	span = heap->span_huge;
	while (span) {
		span_t* span_next = span->next;
#if ENABLE_STATISTICS
		statistics_sub_saturating(&global_statistics.huge_alloc, span_huge_committed(span));
		atomic_fetch_sub_explicit(&heap->huge_block_count, 1, memory_order_relaxed);
#endif
		_rpmalloc_heap_stat_huge_sub(heap, mapped_size, span->mapped_size);
#if ENABLE_DECOMMIT
		_rpmalloc_heap_stat_huge_sub(heap, committed_size, span_huge_committed(span));
#else
		_rpmalloc_heap_stat_huge_sub(heap, committed_size, span->mapped_size);
#endif
		_rpmalloc_heap_stat_huge_sub(heap, allocated_size, (size_t)span->page_size * (size_t)span->page_request);
#if HUGE_CACHE_SLOT_COUNT
		if (!span->configured)
			huge_cache_live_sub(span_huge_committed(span), (size_t)span->page_request * span->page_size);
#endif
#if ENABLE_STATISTICS
		statistics_span_unmap(span);
#endif
		span_memory_interface(span)->memory_unmap(span, span->offset, span->mapped_size);
		span = span_next;
	}
	heap->span_huge = 0;
	memset(heap->local_free, 0, sizeof(heap->local_free));
	memset(heap->page_available, 0, sizeof(heap->page_available));
#if RPMALLOC_HEAP_STATISTICS
	heap->stats.allocated_size = 0;
	heap->stats.committed_size = 0;
	heap->stats.mapped_size = 0;
#endif

#if ENABLE_STATISTICS
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		heap->size_use[iclass].free_total += heap->size_use[iclass].alloc_current;
		heap->size_use[iclass].alloc_current = 0;
	}
#endif
}

////////////
///
/// Extern interface
///
//////

//! A thread that left its heap idle still has it, held apart from the thread local pointer
int
rpmalloc_is_thread_initialized(void) {
	return ((get_thread_heap() != global_heap_default) || global_thread.idle_heap) ? 1 : 0;
}

extern inline RPMALLOC_ALLOCATOR ENTRY_ALIGNED void*
rpmalloc(size_t size) {
	heap_t* heap = get_thread_heap();
	return heap_allocate_block(heap, size, 0);
}

extern inline RPMALLOC_ALLOCATOR ENTRY_ALIGNED void*
rpzalloc(size_t size) {
	heap_t* heap = get_thread_heap();
	return heap_allocate_block(heap, size, size);
}

extern inline ENTRY_ALIGNED void
rpfree(void* ptr) {
	// Not marked as unexpected: in a function this small Apple clang then takes the rest for cold, here and in free and
	// every delete it is inlined in, optimizes it for size and places it apart from the allocation functions
	if (ptr == 0)
		return;
	block_deallocate(ptr);
}

extern inline RPMALLOC_ALLOCATOR ENTRY_ALIGNED void*
rpcalloc(size_t num, size_t size) {
	size_t total;
	if (size_mul_overflow(num, size, &total)) {
		errno = ENOMEM;
		return 0;
	}
	heap_t* heap = get_thread_heap();
	return heap_allocate_block(heap, total, total);
}

//! A block of a page that still fits is kept without entering the heap. A page that handed out realigned blocks takes
//  the heap path, which measures the space from the pointer to the end of its block
extern inline RPMALLOC_ALLOCATOR ENTRY_ALIGNED void*
rprealloc(void* ptr, size_t size) {
	if (EXPECTED(ptr != 0)) {
		page_t* page = block_get_page(ptr);
		if (EXPECTED((page->page_type <= PAGE_LARGE) && ((size_t)page->block_size >= size) &&
		             !atomic_load_explicit(&page->has_realigned, memory_order_relaxed)))
			return ptr;
	}
	heap_t* heap = get_thread_heap();
	return heap_reallocate_block(heap, ptr, size, 0, 0);
}

extern RPMALLOC_ALLOCATOR void*
rpaligned_realloc(void* ptr, size_t alignment, size_t size, size_t oldsize, unsigned int flags) {
	heap_t* heap = get_thread_heap();
	return heap_reallocate_block_aligned(heap, ptr, alignment, size, oldsize, flags);
}

extern RPMALLOC_ALLOCATOR void*
rpaligned_alloc(size_t alignment, size_t size) {
	heap_t* heap = get_thread_heap();
	return heap_allocate_block_aligned(heap, alignment, size, 0);
}

extern RPMALLOC_ALLOCATOR void*
rpaligned_zalloc(size_t alignment, size_t size) {
	heap_t* heap = get_thread_heap();
	return heap_allocate_block_aligned(heap, alignment, size, 1);
}

extern inline RPMALLOC_ALLOCATOR void*
rpaligned_calloc(size_t alignment, size_t num, size_t size) {
	size_t total;
	if (size_mul_overflow(num, size, &total))
		return aligned_calloc_overflow(alignment);
	heap_t* heap = get_thread_heap();
	return heap_allocate_block_aligned(heap, alignment, total, 1);
}

extern inline RPMALLOC_ALLOCATOR void*
rpmemalign(size_t alignment, size_t size) {
	heap_t* heap = get_thread_heap();
	return heap_allocate_block_aligned(heap, alignment, size, 0);
}

//! Checks the alignment as POSIX requires, a power of two multiple of sizeof(void*), in every build, as callers rely on
//  EINVAL to reject an alignment instead of getting a block that is not aligned to it. A power of two that is not
//  smaller than sizeof(void*), itself a power of two, is a multiple of it. errno is set to the error returned, also
//  where the aligned allocation set EINVAL for an alignment of RPMALLOC_MAX_ALIGNMENT or more
extern inline int
rpposix_memalign(void** memptr, size_t alignment, size_t size) {
	if (!memptr || (alignment < sizeof(void*)) || (alignment & (alignment - 1))) {
		errno = EINVAL;
		return EINVAL;
	}
	heap_t* heap = get_thread_heap();
	*memptr = heap_allocate_block_aligned(heap, alignment, size, 0);
	if (EXPECTED(*memptr != 0))
		return 0;
	errno = ENOMEM;
	return ENOMEM;
}

extern inline ENTRY_ALIGNED size_t
rpmalloc_usable_size(void* ptr) {
	return (ptr ? block_usable_size(ptr) : 0);
}

extern void
rpmalloc_linker_reference(void) {
}

////////////
///
/// Initialization and finalization
///
//////

#define HEAP_STATE_ACTIVE 0
#define HEAP_STATE_IDLE 1
#define HEAP_STATE_REAPING 2

//! Take an idle heap back, waiting while a reap holds it. The acquire pairs with the release ending the reap
static NOINLINE void
heap_idle_acquire(heap_t* heap) {
	unsigned int state = HEAP_STATE_IDLE;
	uint32_t spin = 0;
	while (!atomic_compare_exchange_weak_explicit(&heap->idle_state, &state, HEAP_STATE_ACTIVE, memory_order_acquire,
	                                              memory_order_relaxed)) {
		rpmalloc_assert(state != HEAP_STATE_ACTIVE, "Idle heap taken back twice");
		if (state == HEAP_STATE_ACTIVE)
			return;
		if (state == HEAP_STATE_REAPING)
			wait_spin(&spin);
		state = HEAP_STATE_IDLE;
	}
}

//! Make the heap the calling thread left idle its thread heap again. Going idle cleared only the thread local
//  pointer, the platform key and owner thread still name the heap
static NOINLINE void
heap_idle_attach(heap_t* heap) {
	heap_idle_acquire(heap);
	global_thread.idle_heap = 0;
	global_thread.heap = heap;
}

//! Release the heap of an exiting thread. Windows also runs this for the thread exiting the process, after it
//  terminated the other threads, which can have held a lock of the allocator, so there it does nothing on the main
//  thread. Other systems run it only for a thread exiting while the process goes on, the main thread calling
//  pthread_exit included. On Apple, dyld frees thread local storage in a key destructor that usually runs first, and
//  touching it then allocates it again holding the fallback heap, so the heap is released from the value, the heap of
//  the exiting thread. If this key runs first, having reused an index below the key dyld created for the image, thread
//  local storage still holds the heap and is reset, or later destructors on the thread would use the released heap
//  while another thread adopts it
static void
rpmalloc_thread_destructor(void* value) {
#if PLATFORM_WINDOWS
	if (global_thread_is_main)
		return;
#endif
#if defined(__APPLE__)
	if (value && (value != global_heap_default)) {
		if (atomic_load_explicit(&((heap_t*)value)->idle_state, memory_order_relaxed) != HEAP_STATE_ACTIVE) {
			heap_idle_acquire(value);
			if (global_thread.idle_heap == value)
				global_thread.idle_heap = 0;
		}
		if (get_thread_heap() == value)
			set_thread_heap(global_heap_default);
		heap_release_trim(value);
	}
#else
	if (value)
		rpmalloc_thread_finalize();
#endif
}

#if PLATFORM_WINDOWS
//! FlsFree runs the destructor for the value of every thread on the calling thread, it must do nothing once detached
static void NTAPI
rpmalloc_fls_destructor(void* value) {
	if (!global_module_detached)
		rpmalloc_thread_destructor(value);
}
#endif

#if PLATFORM_WINDOWS && !ENABLE_DYNAMIC_LINK && (defined(_MSC_VER) || defined(__MINGW32__))
//! Free the thread destructor slot when a DLL is unloaded, a destructor left in unmapped code crashes the exit of a
//  thread that allocated through it. Does not finalize, the DLL can still allocate later in the unload. An executable
//  only detaches at process exit and stays mapped
static void NTAPI
rpmalloc_tls_detach(PVOID module, DWORD reason, PVOID reserved) {
	(void)sizeof(reserved);
	if (reason != DLL_PROCESS_DETACH)
		return;
	global_module_detached = 1;
	const IMAGE_DOS_HEADER* dos_header = (const IMAGE_DOS_HEADER*)module;
	const IMAGE_NT_HEADERS* nt_headers = (const IMAGE_NT_HEADERS*)pointer_offset(module, dos_header->e_lfanew);
	if ((nt_headers->FileHeader.Characteristics & IMAGE_FILE_DLL) && (fls_key != FLS_OUT_OF_INDEXES)) {
		FlsFree(fls_key);
		fls_key = FLS_OUT_OF_INDEXES;
	}
}

// TLS callbacks are called in section name order, .CRT$XLY runs after the C runtime callbacks
#if defined(_MSC_VER)
#if defined(_M_IX86)
#pragma comment(linker, "/INCLUDE:__tls_used")
#pragma comment(linker, "/INCLUDE:_rpmalloc_tls_detach_callback")
#else
#pragma comment(linker, "/INCLUDE:_tls_used")
#pragma comment(linker, "/INCLUDE:rpmalloc_tls_detach_callback")
#endif
#pragma const_seg(".CRT$XLY")
extern const PIMAGE_TLS_CALLBACK rpmalloc_tls_detach_callback;
const PIMAGE_TLS_CALLBACK rpmalloc_tls_detach_callback = rpmalloc_tls_detach;
#pragma const_seg()
#else
extern const IMAGE_TLS_DIRECTORY _tls_used;
__attribute__((used)) static const void* const rpmalloc_tls_used_reference = &_tls_used;
extern PIMAGE_TLS_CALLBACK rpmalloc_tls_detach_callback;
__attribute__((used, section(".CRT$XLY"))) PIMAGE_TLS_CALLBACK rpmalloc_tls_detach_callback = rpmalloc_tls_detach;
#endif
#endif

#if PLATFORM_POSIX && (defined(__GNUC__) || defined(__clang__))
//! Delete the thread destructor key when the module is unloaded, a destructor left in unmapped code crashes the exit
//  of a thread that allocated through it. Does not finalize, the module can still allocate
__attribute__((destructor)) static void
rpmalloc_module_detach(void) {
	global_module_detached = 1;
	if (pthread_key_created) {
		pthread_key_delete(pthread_key);
		pthread_key_created = 0;
	}
}
#endif

#if defined(__linux__) || defined(__ANDROID__)
//! Read a small (pseudo) file such as /proc/meminfo into a buffer, null terminated. Returns the bytes read, or 0.
//  Avoids stdio, which allocates through malloc: with the malloc override an allocation during initialization
//  re-enters the allocator and waits for the initialization it interrupted
static size_t
os_read_system_file(const char* path, char* buffer, size_t capacity) {
	if (capacity < 2)
		return 0;
	int fd = open(path, O_RDONLY | O_CLOEXEC);
	if (fd < 0)
		return 0;
	size_t total = 0;
	while ((total + 1) < capacity) {
		ssize_t got = read(fd, buffer + total, (capacity - 1) - total);
		if (got <= 0)
			break;
		total += (size_t)got;
	}
	close(fd);
	buffer[total] = 0;
	return total;
}

//! Parse the decimal number at the start of a string, after any blanks
static size_t
os_parse_decimal(const char* text) {
	while ((*text == ' ') || (*text == '\t'))
		++text;
	size_t value = 0;
	while ((*text >= '0') && (*text <= '9'))
		value = (value * 10) + (size_t)(*text++ - '0');
	return value;
}
#endif

static int
rpmalloc_initialize_with(const rpmalloc_interface_t* memory_interface, const rpmalloc_config_t* config);

extern int
rpmalloc_initialize_config(const rpmalloc_interface_t* memory_interface, rpmalloc_config_t* config) {
	int result = rpmalloc_initialize_with(memory_interface, config);
	if (config)
		*config = global_config;
	return result;
}

extern int
rpmalloc_initialize(const rpmalloc_interface_t* memory_interface) {
	int result = rpmalloc_initialize_with(memory_interface, 0);
	return (result == RPMALLOC_ALREADY_INITIALIZED) ? 0 : result;
}

//! Initialize the allocator with the given configuration, or the current one if null. If the allocator is already
//  initialized, also by another thread initializing it concurrently, returns RPMALLOC_ALREADY_INITIALIZED without
//  applying the memory interface and configuration. Only the initializing thread copies the configuration and the
//  memory interface, once no other thread can be initializing it. Returns -1 if huge pages were requested but are not
//  available, leaving the allocator uninitialized and enable_huge_pages cleared so the caller can initialize again
//  without them. With ENABLE_OVERRIDE unmap_on_finalize is cleared, the C runtime's own allocations stay in use after a
//  finalize. Huge block mappings are sized and advised for transparent huge pages only if the huge page size is a
//  multiple of the page size and at most 2MiB, larger ones (32MiB and 512MiB with 16KiB and 64KiB page kernels) would
//  round every huge block up to one
static int
rpmalloc_initialize_with(const rpmalloc_interface_t* memory_interface, const rpmalloc_config_t* config) {
	for (;;) {
		int state = atomic_load_explicit(&global_rpmalloc_init_state, memory_order_acquire);
		if (state == RPMALLOC_INIT_DONE) {
			rpmalloc_thread_initialize();
			return RPMALLOC_ALREADY_INITIALIZED;
		}
		if (state == RPMALLOC_INIT_RUNNING) {
			while (atomic_load_explicit(&global_rpmalloc_init_state, memory_order_acquire) == RPMALLOC_INIT_RUNNING)
				thread_yield();
			continue;
		}
		int expected = RPMALLOC_INIT_UNINIT;
		if (atomic_compare_exchange_strong_explicit(&global_rpmalloc_init_state, &expected, RPMALLOC_INIT_RUNNING,
		                                            memory_order_acq_rel, memory_order_acquire))
			break;
	}

	if (config)
		global_config = *config;

	const int huge_pages_requested = global_config.enable_huge_pages;

	if (memory_interface)
		global_memory_interface_copy = *memory_interface;
	else
		memset(&global_memory_interface_copy, 0, sizeof(global_memory_interface_copy));
	if (!global_memory_interface_copy.memory_map || !global_memory_interface_copy.memory_unmap) {
		global_memory_interface_copy.memory_map = os_mmap;
		global_memory_interface_copy.memory_commit = os_mcommit;
		global_memory_interface_copy.memory_decommit = os_mdecommit;
		global_memory_interface_copy.memory_unmap = os_munmap;
	}

#if ENABLE_OVERRIDE
	global_config.unmap_on_finalize = 0;
#endif

#if PLATFORM_WINDOWS
	SYSTEM_INFO system_info;
	memset(&system_info, 0, sizeof(system_info));
	GetSystemInfo(&system_info);
	os_map_granularity = system_info.dwAllocationGranularity;
	os_virtualalloc2 = 0;
	{
		HMODULE kernelbase = GetModuleHandleW(L"kernelbase.dll");
		if (kernelbase)
			os_virtualalloc2 = (virtualalloc2_fn)(void (*)(void))GetProcAddress(kernelbase, "VirtualAlloc2");
	}
#else
	os_map_granularity = (size_t)sysconf(_SC_PAGESIZE);
#endif

#if PLATFORM_WINDOWS
	os_page_size = system_info.dwPageSize;
#else
	os_page_size = os_map_granularity;
#endif
#if ENABLE_OVERRIDE
	os_system_page_size = os_page_size;
#endif
	os_huge_pages = 0;
	os_thp = 0;
	os_thp_capable = 0;
	os_huge_page_shift = 0;

	global_cpu_count = 0;
#if PLATFORM_WINDOWS
	{
		// 0xFFFF is ALL_PROCESSOR_GROUPS, a process runs on every group from Windows 11
		HMODULE kernel32 = GetModuleHandleW(L"kernel32.dll");
		active_processor_count_fn active_processor_count = 0;
		if (kernel32)
			active_processor_count =
			    (active_processor_count_fn)(void (*)(void))GetProcAddress(kernel32, "GetActiveProcessorCount");
		if (active_processor_count)
			global_cpu_count = (uint32_t)active_processor_count(0xFFFF);
	}
	if (!global_cpu_count)
		global_cpu_count = (uint32_t)system_info.dwNumberOfProcessors;
#else
#if defined(__linux__) && defined(SYS_sched_getaffinity)
	{
		// The system call returns the bytes of the affinity mask it copied, the C library wrapper needs _GNU_SOURCE
		unsigned long cpu_mask[1024 / (8 * sizeof(unsigned long))];
		long mask_size = syscall(SYS_sched_getaffinity, 0, sizeof(cpu_mask), cpu_mask);
		for (long iword = 0; iword < (mask_size / (long)sizeof(unsigned long)); ++iword) {
			for (unsigned long word = cpu_mask[iword]; word; word &= word - 1)
				++global_cpu_count;
		}
	}
#endif
	if (!global_cpu_count) {
		long cpu_online = sysconf(_SC_NPROCESSORS_ONLN);
		global_cpu_count = (cpu_online > 0) ? (uint32_t)cpu_online : 0;
	}
#endif
	atomic_store_explicit(&global_page_decommit_delay, PAGE_DECOMMIT_DELAY_MS, memory_order_relaxed);

	rpmalloc_assert(!(global_config.page_size & (global_config.page_size - 1)),
	                "Configured page size must be a power of two");

	if (!memory_interface || (global_config.page_size < os_page_size))
		global_config.page_size = os_page_size;

	if (global_config.enable_huge_pages) {
#if PLATFORM_WINDOWS
		HANDLE token = 0;
#if WINAPI_FAMILY_PARTITION(WINAPI_PARTITION_APP | WINAPI_PARTITION_SYSTEM)
		size_t large_page_minimum = GetLargePageMinimum();
#else
		size_t large_page_minimum = 2 * 1024 * 1024;
#endif
		if (large_page_minimum)
			OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &token);
		if (token) {
			LUID luid;
			if (LookupPrivilegeValue(0, SE_LOCK_MEMORY_NAME, &luid)) {
				TOKEN_PRIVILEGES token_privileges;
				memset(&token_privileges, 0, sizeof(token_privileges));
				token_privileges.PrivilegeCount = 1;
				token_privileges.Privileges[0].Luid = luid;
				token_privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
				if (AdjustTokenPrivileges(token, FALSE, &token_privileges, 0, 0, 0)) {
					if (GetLastError() == ERROR_SUCCESS)
						os_huge_pages = 1;
				}
			}
			CloseHandle(token);
		}
		// The builtin page geometry needs a power of two no larger than LARGE_PAGE_SIZE
		if (os_huge_pages &&
		    ((large_page_minimum & (large_page_minimum - 1)) || (large_page_minimum > LARGE_PAGE_SIZE)))
			os_huge_pages = 0;
		if (os_huge_pages) {
			if (large_page_minimum > os_page_size)
				os_page_size = large_page_minimum;
			if (large_page_minimum > os_map_granularity)
				os_map_granularity = large_page_minimum;
		}
#elif defined(__linux__)
		size_t huge_page_size = 0;
		char meminfo[4096];
		if (os_read_system_file("/proc/meminfo", meminfo, sizeof(meminfo))) {
			const char* line = strstr(meminfo, "Hugepagesize:");
			if (line)
				huge_page_size = os_parse_decimal(line + 13) * 1024;
		}
		// The builtin page geometry cannot use default huge pages above LARGE_PAGE_SIZE (as 1GiB), but mmap is passed
		// the huge page size, so a 2MiB pool can still be used
		if (huge_page_size & (huge_page_size - 1))
			huge_page_size = 0;
		if (huge_page_size > LARGE_PAGE_SIZE)
			huge_page_size = 2 * 1024 * 1024;
#if defined(MAP_HUGETLB)
		if (huge_page_size) {
			// Hugepagesize is reported also with an empty pool, and the kernel can reject its MAP_HUGE_* size, so probe
			// by mapping one huge page with the huge page flags of real mappings
			size_t huge_shift = 0;
			while (((size_t)1 << huge_shift) < huge_page_size)
				++huge_shift;
			int probe_flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_HUGETLB;
#if defined(MAP_HUGE_SHIFT)
			probe_flags |= (int)(huge_shift << MAP_HUGE_SHIFT);
#endif
			void* probe = mmap(0, huge_page_size, PROT_READ | PROT_WRITE, probe_flags, -1, 0);
			if ((probe != MAP_FAILED) && probe) {
				munmap(probe, huge_page_size);
				os_huge_pages = 1;
				os_huge_page_shift = huge_shift;
				os_page_size = huge_page_size;
				os_map_granularity = huge_page_size;
			}
		}
#endif
#elif defined(__FreeBSD__)
		int rc;
		size_t sz = sizeof(rc);

		if (sysctlbyname("vm.pmap.pg_ps_enabled", &rc, &sz, NULL, 0) == 0 && rc == 1) {
			os_huge_pages = 1;
			os_page_size = 2 * 1024 * 1024;
			os_map_granularity = os_page_size;
		}
#elif defined(__APPLE__)
#if defined(__x86_64__) && !TARGET_OS_IPHONE && !TARGET_OS_SIMULATOR
		// Superpages are only supported on x86-64, Apple silicon has no huge page support
		os_huge_pages = 1;
		os_page_size = 2 * 1024 * 1024;
		os_map_granularity = os_page_size;
#endif
#elif defined(__NetBSD__)
		os_huge_pages = 1;
		os_page_size = 2 * 1024 * 1024;
		os_map_granularity = os_page_size;
#endif
	}

	if (huge_pages_requested && !os_huge_pages) {
		global_config.enable_huge_pages = 0;
		atomic_store_explicit(&global_rpmalloc_init_state, RPMALLOC_INIT_UNINIT, memory_order_release);
		return -1;
	}

	global_config.enable_huge_pages = os_huge_pages;

	if (os_huge_pages) {
		while (((size_t)1 << os_huge_page_shift) < os_page_size)
			++os_huge_page_shift;
	}

	if (!memory_interface || (global_config.page_size < os_page_size))
		global_config.page_size = os_page_size;

#if PLATFORM_WINDOWS
	// Large pages on Windows must be committed when mapped and can never be decommitted
	if (global_config.enable_huge_pages)
		global_config.disable_decommit = 1;
#endif
#if !ENABLE_DECOMMIT
	global_config.disable_decommit = 1;
#endif

	os_reserve_only = 0;
#if defined(__linux__) && ENABLE_DECOMMIT
	if (global_config.reserve_only && !global_config.disable_decommit && !os_huge_pages &&
	    (global_memory_interface->memory_map == os_mmap))
		os_reserve_only = 1;
#endif
	// Never cleared, spans mapped reserve-only can be kept across a finalize
#if defined(__linux__) && ENABLE_DECOMMIT
	if (os_reserve_only)
		os_reserve_protect = 1;
#endif
	global_config.reserve_only = os_reserve_only;

	os_huge_reserve = 0;
#if ARCH_64BIT && ENABLE_DECOMMIT
	if (!global_config.disable_decommit && !os_huge_pages && (global_memory_interface->memory_map == os_mmap)) {
		os_huge_reserve = 1;
#if defined(__linux__) || defined(__ANDROID__)
		char overcommit[16];
		if (os_read_system_file("/proc/sys/vm/overcommit_memory", overcommit, sizeof(overcommit)) &&
		    (overcommit[0] == '2'))
			os_huge_reserve = 0;
#endif
	}
#endif

	int thp_always = 0;
#if defined(__linux__) || defined(__ANDROID__)
	if (!os_huge_pages && !global_config.disable_thp) {
		char thp_state[64];
		int thp_mode = 1;
		if (os_read_system_file("/sys/kernel/mm/transparent_hugepage/enabled", thp_state, sizeof(thp_state)))
			thp_mode = strstr(thp_state, "[never]") ? 0 : (strstr(thp_state, "[always]") ? 2 : 1);
		os_thp_size = 2 * 1024 * 1024;
		if (os_read_system_file("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size", thp_state, sizeof(thp_state))) {
			size_t thp_size = os_parse_decimal(thp_state);
			if (thp_size && !(thp_size & (thp_size - 1)))
				os_thp_size = thp_size;
		}
		// The huge page size can have a mode of its own, and the process can have huge pages disabled
		char thp_path[96];
		snprintf(thp_path, sizeof(thp_path), "/sys/kernel/mm/transparent_hugepage/hugepages-%ukB/enabled",
		         (unsigned int)(os_thp_size / 1024));
		if (os_read_system_file(thp_path, thp_state, sizeof(thp_state)) && !strstr(thp_state, "[inherit]"))
			thp_mode = strstr(thp_state, "[never]") ? 0 : (strstr(thp_state, "[always]") ? 2 : 1);
#if defined(PR_GET_THP_DISABLE)
		if (prctl(PR_GET_THP_DISABLE, 0, 0, 0, 0) > 0)
			thp_mode = 0;
#endif
		thp_always = (thp_mode == 2);
		os_thp = thp_always || ((thp_mode == 1) && global_config.enable_thp);
		os_thp_capable =
		    (thp_mode != 0) && (os_thp_size >= global_config.page_size) && (os_thp_size <= (2 * 1024 * 1024));
	}
	if (global_config.disable_thp)
		(void)prctl(PR_SET_THP_DISABLE, 1, 0, 0, 0);
#endif
	// Small page spans use huge pages only if one fits in a span, not with the 512MiB huge pages of 64KiB base pages
	int thp_small_span = os_thp && (os_thp_size < SPAN_SIZE);
	global_config.enable_thp = thp_small_span;
	os_thp_always = thp_always;
	global_thp_mask = 0;
#if defined(MADV_HUGEPAGE)
	global_thp_nohuge_mask = 0;
#endif
	global_thp_small_page = 0;
	if (os_thp) {
		if ((os_thp_size >= global_config.page_size) && (os_thp_size <= (2 * 1024 * 1024)))
			global_thp_mask |= (1U << PAGE_HUGE);
#if defined(MADV_HUGEPAGE)
		if (thp_always)
			global_thp_nohuge_mask =
			    ((1U << PAGE_SMALL) | (1U << PAGE_MEDIUM_SMALL) | (1U << PAGE_MEDIUM_LARGE) | (1U << PAGE_LARGE)) &
			    ~global_thp_mask;
#endif
		if (thp_small_span) {
			size_t thp_page = os_thp_size / SMALL_PAGE_SIZE;
			global_thp_small_page = (thp_page > SPAN_SMALL_FIRST_PAGE) ? (uint32_t)thp_page : SPAN_SMALL_FIRST_PAGE;
		}
	} else if (os_thp_capable) {
		// Mode "madvise" without enable_thp: huge blocks still get huge pages, which cost little memory as their
		// mappings are rounded up to whole huge pages only by at most an eighth of their size
		global_thp_mask |= (1U << PAGE_HUGE);
	}

	const uint32_t page_free_overflow_default[4] = {16, 8, 4, 2};
	const uint32_t page_free_retain_default[4] = {4, 2, 1, 1};
	const uint32_t builtin_page_size[4] = {SMALL_PAGE_SIZE, MEDIUM_SMALL_PAGE_SIZE, MEDIUM_LARGE_PAGE_SIZE,
	                                       LARGE_PAGE_SIZE};
	for (unsigned int itype = 0; itype < 4; ++itype) {
		int page_can_decommit =
		    !global_config.disable_decommit && ((size_t)builtin_page_size[itype] >= global_config.page_size);
		global_page_free_overflow[itype] = page_can_decommit ? page_free_overflow_default[itype] : 0xFFFFFFFFU;
		global_page_free_retain[itype] = page_can_decommit ? page_free_retain_default[itype] : 0xFFFFFFFFU;
	}

#if PLATFORM_WINDOWS
	if (!global_module_detached)
		fls_key = FlsAlloc(&rpmalloc_fls_destructor);
#else
	if (!global_module_detached)
		pthread_key_created = (pthread_key_create(&pthread_key, rpmalloc_thread_destructor) == 0);
#endif

#if PLATFORM_WINDOWS
	if (!global_main_thread_taken) {
		global_main_thread_taken = 1;
		global_thread_is_main = 1;
	}
#endif
	global_heap_orphan.owner_thread = ORPHAN_HEAP_OWNER;

	atomic_store_explicit(&global_rpmalloc_init_state, RPMALLOC_INIT_DONE, memory_order_release);

	rpmalloc_thread_initialize();

	return 0;
}

extern const rpmalloc_config_t*
rpmalloc_config(void) {
	return &global_config;
}

#if ENABLE_LEAK_DETECTION
//! Number of heap lists walked by the leak detection
#define HEAP_LIST_COUNT (5 + RPMALLOC_FIRST_CLASS_HEAPS)

//! Blocks of the size classes counted as allocated by every heap, and by the orphan heap for the orphan pages.
//  Includes the blocks other threads freed that their heap has not collected yet
static long long
statistics_outstanding_blocks(void) {
	heap_t* lists[HEAP_LIST_COUNT] = {global_heap_used, global_heap_queue, global_heap_queue_first_class,
	                                  global_heap_queue_first_class_empty, global_heap_pristine};
#if RPMALLOC_FIRST_CLASS_HEAPS
	lists[HEAP_LIST_COUNT - 1] = global_heap_configured;
#endif
	long long outstanding = 0;
	for (int ilist = 0; ilist < HEAP_LIST_COUNT; ++ilist) {
		for (heap_t* heap = lists[ilist]; heap; heap = heap->next) {
			for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
				outstanding += heap->size_use[iclass].alloc_current;
		}
	}
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
		outstanding += global_heap_orphan.size_use[iclass].alloc_current;
	return outstanding;
}

//! Blocks in the thread free lists of the initialized pages of a span. Walks the span rather than the available
//  lists, as an orphan page is in none of the lists of a heap
static long long
span_deferred_block_count(span_t* span) {
	long long deferred = 0;
	for (uint32_t ipage = span_first_page(span); ipage < span->page_initialized; ++ipage) {
		page_t* page = span_get_page(span, ipage);
		uint64_t token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
		deferred += (long long)(uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK);
	}
	return deferred;
}

//! Blocks other threads freed that still wait in the heap level lists of full pages or the page thread free lists.
//  They stay counted in alloc_current until their heap collects them, so the outstanding count less these is the
//  blocks not freed. Huge blocks are freed at once and never wait. The heap level lists are read from their count,
//  the spans of a heap are walked and must not be unmapped meanwhile by rpmalloc_heap_free_all. The other calls
//  freeing all of a listed heap take its spans under the lock (see heap_free_all_take_spans)
static long long
statistics_pending_deferred_blocks(void) {
	heap_t* lists[HEAP_LIST_COUNT] = {global_heap_used, global_heap_queue, global_heap_queue_first_class,
	                                  global_heap_queue_first_class_empty, global_heap_pristine};
#if RPMALLOC_FIRST_CLASS_HEAPS
	lists[HEAP_LIST_COUNT - 1] = global_heap_configured;
#endif
	long long deferred = 0;
	for (int ilist = 0; ilist < HEAP_LIST_COUNT; ++ilist) {
		for (heap_t* heap = lists[ilist]; heap; heap = heap->next) {
			deferred += (long long)atomic_load_explicit(&heap->thread_free_count, memory_order_relaxed);
			for (uint32_t itype = 0; itype < 4; ++itype) {
				if (heap->span_partial[itype])
					deferred += span_deferred_block_count(heap->span_partial[itype]);
			}
			for (span_t* span = heap->span_full; span; span = span->next)
				deferred += span_deferred_block_count(span);
		}
	}
	return deferred;
}

#if ENABLE_ASSERTS && PAGE_SHARE_DELAY_MS
//! Committed size of the pages of a span counted in global_page_memory
static size_t
span_counted_size(span_t* span) {
	size_t size = 0;
	for (uint32_t ipage = span_first_page(span); ipage < span->page_initialized; ++ipage) {
		page_t* page = span_get_page(span, ipage);
		size += page->commit_counted ? page->commit_size : 0;
	}
	return size;
}

//! Committed size of all pages counted in global_page_memory, to check the counter
static size_t
page_memory_counted_size(void) {
	heap_t* lists[HEAP_LIST_COUNT] = {global_heap_used, global_heap_queue, global_heap_queue_first_class,
	                                  global_heap_queue_first_class_empty, global_heap_pristine};
#if RPMALLOC_FIRST_CLASS_HEAPS
	lists[HEAP_LIST_COUNT - 1] = global_heap_configured;
#endif
	size_t size = 0;
	for (int ilist = 0; ilist < HEAP_LIST_COUNT; ++ilist) {
		for (heap_t* heap = lists[ilist]; heap; heap = heap->next) {
			for (uint32_t itype = 0; itype < 4; ++itype)
				size += heap->span_partial[itype] ? span_counted_size(heap->span_partial[itype]) : 0;
			for (span_t* span = heap->span_full; span; span = span->next)
				size += span_counted_size(span);
		}
	}
	return size;
}
#endif
#endif

//! The huge block cache is flushed, it must not hold memory across a reinitialization that can change the page size.
//  The leak check assumes every other thread has finalized. With unmap_on_finalize the huge blocks no heap tracks are
//  unmapped from the global huge span list, and every heap is freed before any heap block is unmapped: heaps share a
//  block (see heap_allocate_new) that only its owner, the heap with a non-zero mapped size, unmaps
extern void
rpmalloc_finalize(void) {
	if (atomic_load_explicit(&global_rpmalloc_init_state, memory_order_acquire) != RPMALLOC_INIT_DONE)
		return;
	rpmalloc_thread_finalize();

#if HUGE_CACHE_SLOT_COUNT
	huge_cache_flush();
#endif

#if ENABLE_LEAK_DETECTION && ENABLE_ASSERTS
	rpmalloc_assert(statistics_outstanding_blocks() <= statistics_pending_deferred_blocks(), "Memory leak detected");
	rpmalloc_assert(atomic_load_explicit(&global_statistics.huge_alloc, memory_order_relaxed) == 0,
	                "Memory leak detected");
#if PAGE_SHARE_DELAY_MS
	rpmalloc_assert(page_memory_counted_size() ==
	                    atomic_load_explicit(&global_page_memory.committed, memory_order_relaxed),
	                "Committed page memory out of sync");
#endif
#endif

	if (global_config.unmap_on_finalize) {
#if !ENABLE_OVERRIDE
		span_huge_global_unmap();
#endif
		for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
			atomic_store_explicit(&global_page_orphan[iclass], 0, memory_order_relaxed);
		for (uint32_t itype = 0; itype < 4; ++itype)
			atomic_store_explicit(&global_page_orphan_empty[itype], 0, memory_order_relaxed);
#if PAGE_SHARE_DELAY_MS
#if ENABLE_ASSERTS
		size_t shared = 0;
		for (uint32_t itype = 0; itype < 4; ++itype) {
			for (page_t* page = global_page_shared[itype].head; page; page = page->next)
				shared += page->commit_size;
		}
		rpmalloc_assert(shared == atomic_load_explicit(&global_page_memory.shared, memory_order_relaxed),
		                "Shared page memory out of sync");
#endif
		for (uint32_t itype = 0; itype < 4; ++itype) {
			global_page_shared[itype].head = 0;
			global_page_shared[itype].tail = 0;
			atomic_store_explicit(&global_page_shared_hint[itype], 0, memory_order_relaxed);
		}
		atomic_store_explicit(&global_page_memory.committed, 0, memory_order_relaxed);
		atomic_store_explicit(&global_page_memory.shared, 0, memory_order_relaxed);
#endif
#if ENABLE_STATISTICS
		memset(global_heap_orphan.size_use, 0, sizeof(global_heap_orphan.size_use));
#endif
		heap_t* owners = 0;
		heap_t* heap = global_heap_pristine;
		global_heap_pristine = 0;
		while (heap) {
			heap_t* heap_next = heap->next;
			heap_free_all(heap);
			if (heap->mapped_size) {
				heap->next = owners;
				owners = heap;
			}
			heap = heap_next;
		}
#if RPMALLOC_FIRST_CLASS_HEAPS
		heap_t* queues[4] = {global_heap_queue, global_heap_queue_first_class, global_heap_queue_first_class_empty,
		                     global_heap_configured};
		global_heap_configured = 0;
		global_heap_configured_sweep = 0;
		global_heap_config = 0;
		global_heap_config_free = 0;
		heap_config_block_t* config_block = global_heap_config_block;
		global_heap_config_block = 0;
		while (config_block) {
			heap_config_block_t* block_next = config_block->next;
#if ENABLE_STATISTICS
			if (os_commit_on_demand())
				statistics_unmap_active(global_memory_interface, config_block->mapped_size);
#endif
			global_memory_interface->memory_unmap(config_block, config_block->offset, config_block->mapped_size);
			config_block = block_next;
		}
#else
		heap_t* queues[3] = {global_heap_queue, global_heap_queue_first_class, global_heap_queue_first_class_empty};
#endif
		global_heap_queue = 0;
		global_heap_queue_first_class = 0;
		global_heap_queue_first_class_empty = 0;
		global_heap_orphan_next = 0;
		global_heap_orphan_linked = 0;
		atomic_store_explicit(&global_heap_queued, 0, memory_order_relaxed);
		global_heap_release_ms = 0;
		for (int iqueue = 0; iqueue < (int)(sizeof(queues) / sizeof(queues[0])); ++iqueue) {
			heap = queues[iqueue];
			while (heap) {
				heap_t* heap_next = heap->next;
				heap_free_all(heap);
				if (heap->mapped_size) {
					heap->next = owners;
					owners = heap;
				}
				heap = heap_next;
			}
		}
		heap = global_heap_used;
		global_heap_used = 0;
		while (heap) {
			heap_t* heap_next = heap->next;
			heap_free_all(heap);
			if (heap->mapped_size) {
				heap->next = owners;
				owners = heap;
			}
			heap = heap_next;
		}
		while (owners) {
			heap_t* owner_next = owners->next;
			heap_unmap(owners);
			owners = owner_next;
		}
#if ENABLE_STATISTICS
		memset(&global_statistics, 0, sizeof(global_statistics));
#endif
	}

#if PLATFORM_WINDOWS
	if (fls_key != FLS_OUT_OF_INDEXES) {
		FlsFree(fls_key);
		fls_key = FLS_OUT_OF_INDEXES;
	}
#else
	if (pthread_key_created) {
		pthread_key_delete(pthread_key);
		pthread_key_created = 0;
	}
#endif

	global_heap_creating = 0;
	atomic_store_explicit(&global_rpmalloc_init_state, RPMALLOC_INIT_UNINIT, memory_order_release);
}

//! Unless the allocator is initialized, as while another thread initializes it, after a finalize or after a failed
//  initialization, the thread initializes it or waits for its initialization, which ends by taking the thread heap
//  here. A heap taken before the thread exit destructor is registered would never be released, and the acquire load
//  pairing with the release store of the done state makes the global setup visible to the thread
extern void
rpmalloc_thread_initialize(void) {
	if (get_thread_heap() == global_heap_default) {
		if (atomic_load_explicit(&global_rpmalloc_init_state, memory_order_acquire) != RPMALLOC_INIT_DONE)
			rpmalloc_initialize(0);
		else if (global_thread.idle_heap)
			heap_idle_attach(global_thread.idle_heap);
		else
			get_thread_heap_allocate();
	}
}

//! The thread free chain is pushed, its blocks would stay hidden from their owners while the thread idles. Only the
//  thread local pointer is reset: the platform key still names the heap, so the thread exit destructor takes it back
//  from the idle state. A free by the thread meanwhile takes the cross-thread path without the free chain, which is
//  safe alongside a reap, and an allocation takes the heap back
extern void
rpmalloc_thread_idle_begin(void) {
	thread_free_chain_flush(&global_thread);
	heap_t* heap = get_thread_heap();
	if ((heap == global_heap_default) || heap->first_class)
		return;
	if (heap->activity != heap->idle_activity) {
		heap->idle_activity = heap->activity;
		heap->idle_ms = monotonic_time_ms();
	}
	global_thread.idle_heap = heap;
	global_thread.heap = global_heap_default;
	atomic_store_explicit(&heap->idle_state, HEAP_STATE_IDLE, memory_order_release);
}

extern void
rpmalloc_thread_idle_end(void) {
	heap_t* heap = global_thread.idle_heap;
	if (heap)
		heap_idle_attach(heap);
}

//! The thread free chain is pushed, the thread has no flush point left. The thread is left with the fallback heap
//  before its heap is released, as by rpmalloc_heap_thread_set_current and the Apple thread destructor: once queued
//  the heap can be adopted by another thread while the release goes on, sweeping a retired heap and calling its
//  memory interface, and a callback allocating through rpmalloc would otherwise allocate from the adopted heap
extern void
rpmalloc_thread_finalize(void) {
	if (global_thread.idle_heap)
		heap_idle_attach(global_thread.idle_heap);
	thread_free_chain_release();
#if !defined(__APPLE__)
	global_thread.chain_exit = CHAIN_EXIT_FINALIZED;
#endif
	heap_t* heap = get_thread_heap();
	if (heap != global_heap_default) {
		set_thread_heap(global_heap_default);
		heap_release_trim(heap);
	}
}

//! Hand the heap local free list of a size class back to its page, the list holds the blocks of a single page as
//  page_push_local_free_to_heap hands the heap a page list whole. Then adopt the blocks other threads freed into the
//  available pages of the class. A queued page, also one a free queues while its list is claimed, is left to the
//  pending list, which retires it if empty and not the last available page. The other pages left without used blocks
//  are retired here, the last available page included. No block of them is held, so no free can queue them
static void
heap_collect_size_class(heap_t* heap, uint32_t size_class) {
	block_t* block = heap->local_free[size_class];
	if (block) {
		heap->local_free[size_class] = 0;
		page_t* page = block_get_page(block);
		block_t* last = block;
		uint32_t count = 1;
		while (last->next) {
			last = last->next;
			++count;
		}
		last->next = page->local_free;
		page->local_free = block;
		page->block_used -= count;
		if (UNEXPECTED(page->is_full != 0))
			page_full_to_available(page);
	}
	page_t* page = heap->page_available[size_class];
	while (page) {
		page_t* next = page->next;
		unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_acquire);
		int queued = 0;
		while (token) {
			if (token & THREAD_FREE_QUEUED) {
				queued = 1;
				break;
			}
			if (atomic_compare_exchange_weak_explicit(&page->thread_free, &token, 0, memory_order_acquire,
			                                          memory_order_relaxed))
				break;
		}
		if (queued) {
			page = next;
			continue;
		}
		if (token) {
			block_t* first;
			uint32_t count = page_block_from_thread_free_list(page, token, &first);
			if (count) {
				if (page->local_free) {
					block_t* last = first;
					while (last->next)
						last = last->next;
					last->next = page->local_free;
				}
				page->local_free = first;
				page->remote_fed = 1;
				rpmalloc_assert(count <= page->block_used, "Page thread free list count internal failure");
				page->block_used -= count;
				_rpmalloc_stat_add_free(heap, page->size_class, count);
				_rpmalloc_heap_stat_blocks(heap, page->block_size, -(int32_t)count);
			}
		}
		if (!page->block_used) {
			if (heap->page_available[size_class] == page) {
				heap->page_available[size_class] = next;
				if (next)
					next->prev = page->prev;
			} else {
				page_available_unlink(heap, page);
			}
			heap_page_free(heap, page);
		}
		page = next;
	}
}

//! Check if a released first class heap still holds a block not freed. After collecting the blocks freed by the owner
//  and other threads, a page holds a live block if it counts more used blocks than its thread free list holds, or if
//  it is queued, as a free of its last used block queues it before pushing it to the pending list and still writes
//  the page and reads its heap until then. Walks every initialized page of the heap, once per release. In heap
//  statistics builds the untracked huge blocks it allocated as a thread heap, counted until freed, also keep it from
//  being handed to a first class request as empty
static int
heap_has_live_blocks(heap_t* heap) {
	if (heap->span_huge)
		return 1;
#if RPMALLOC_HEAP_STATISTICS
	if (atomic_load_explicit(&heap->stats.huge_mapped_size, memory_order_relaxed))
		return 1;
#endif
	heap_collect_thread_free(heap);
	if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
		heap_collect_pending_pages(heap);
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
		heap_collect_size_class(heap, iclass);
	for (uint32_t ilist = 0; ilist < 5; ++ilist) {
		span_t* list = (ilist < 4) ? heap->span_partial[ilist] : heap->span_full;
		for (span_t* span = list; span; span = span->next) {
			for (uint32_t ipage = span_first_page(span); ipage < span->page_initialized; ++ipage) {
				page_t* page = span_get_page(span, ipage);
				unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_acquire);
				uint32_t deferred = (uint32_t)((token >> 32ULL) & THREAD_FREE_COUNT_MASK);
				if ((page->block_used > deferred) || (token & THREAD_FREE_QUEUED))
					return 1;
			}
		}
	}
	return 0;
}

#if RPMALLOC_FIRST_CLASS_HEAPS
//! Retire a configured heap released holding live blocks, counting what the sweeps wait for (see heap_retired_sweep).
//  After collecting the blocks freed so far, each page holding a used block is flagged full, taking its thread free
//  list, so the frees of its blocks come through the heap level lists. A free into the thread free list queues the page
//  by comparing the list size with the used block count, read without synchronization and stale while the heap takes
//  the list, so a page could be left holding every used block in its list without being queued, which would keep the
//  heap retired. A queued page is left as it is, its freeing thread may still push it to the pending list, and counts
//  one more than its used blocks until the sweep takes it from that list. No page is queued afterwards. A retired heap
//  allocates no more and keeps no free page committed: the pages left without used blocks are freed, the last
//  available page of each size class included, and every committed free page is decommitted through the memory
//  interface of the heap, in batches of contiguous pages, unless the heap has the OFF decommit policy. The sweeps
//  decommit the pages freed later (see heap_retired_take_free_pages)
static size_t
heap_retire_pages(heap_t* heap) {
	heap_collect_thread_free(heap);
	if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
		heap_collect_pending_pages(heap);
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
		heap_collect_size_class(heap, iclass);
	size_t used = 0;
	for (uint32_t ilist = 0; ilist < 5; ++ilist) {
		span_t* list = (ilist < 4) ? heap->span_partial[ilist] : heap->span_full;
		for (span_t* span = list; span; span = span->next) {
			for (uint32_t ipage = span_first_page(span); ipage < span->page_initialized; ++ipage) {
				page_t* page = span_get_page(span, ipage);
				unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_acquire);
				while (!(token & (THREAD_FREE_QUEUED | THREAD_FREE_FULL)) && page->block_used &&
				       !atomic_compare_exchange_weak_explicit(&page->thread_free, &token, THREAD_FREE_FULL,
				                                              memory_order_acquire, memory_order_acquire)) {
				}
				if (token & THREAD_FREE_QUEUED) {
					used += (size_t)page->block_used + 1;
					continue;
				}
				if (!page->block_used)
					continue;
				if (!(token & THREAD_FREE_FULL)) {
					block_t* block;
					uint32_t count = page_block_from_thread_free_list(page, token, &block);
					if (count) {
						block_t* tail = block;
						while (tail->next)
							tail = tail->next;
						tail->next = page->local_free;
						page->local_free = block;
						page->remote_fed = 1;
						page->block_used -= count;
						_rpmalloc_stat_add_free(heap, page->size_class, count);
						_rpmalloc_heap_stat_blocks(heap, page->block_size, -(int32_t)count);
					}
					if (!page->block_used) {
						atomic_store_explicit(&page->thread_free, 0, memory_order_relaxed);
						page_available_to_free(page);
						heap_retired_page_free_kept(heap, page);
						continue;
					}
				}
				used += page->block_used;
			}
		}
	}
	if (heap_decommit_policy(heap) != RPMALLOC_DECOMMIT_OFF) {
		for (uint32_t itype = 0; itype < 4; ++itype)
			heap_page_free_decommit(heap, itype, 0);
	}
	return used;
}
#endif

//! Release the memory of a free page. A page of a span committing on demand is decommitted. A page of a span mapped
//  fully committed, or whose decommit is refused (as when decommit was disabled after its span was mapped), is purged
//  and stays committed. Purging needs the default OS interface without huge pages, as a custom interface may give the
//  range no meaning other than decommit
static void
page_trim_memory(page_t* page) {
	if (page->is_decommitted)
		return;
	if (page->commit_on_demand) {
		page_decommit_memory_pages(page);
		if (page->is_decommitted)
			return;
	}
	size_t commit_size = page->commit_size;
	if (!commit_size || (span_memory_interface(page_get_span(page))->memory_map != os_mmap) || os_huge_pages ||
	    (page_get_size(page) < global_config.page_size))
		return;
	if (os_mpurge(page_memory_start(page), commit_size) != 0)
		return;
#if defined(MADV_FREE_REUSE)
	page->is_purged = 1;
#endif
	page->is_zero = 0;
	page->touched_size = 0;
	page->block_initialized = 0;
}

//! Unmap every cached huge block mapping, decommit every shared free page and release the memory of exited threads no
//  block is left in, which no heap holds. A program calls it once when it wants the memory back, so it takes every heap
//  released before the call, however short ago
static void
shared_memory_trim(void) {
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_flush();
#endif
	uint64_t now = monotonic_time_ms();
	shared_decommit_begin();
#if PAGE_SHARE_DELAY_MS
	page_shared_decommit_unused(now, 0, SIZE_MAX);
#endif
	// First, as it waits for the heap lock for a moment, which the other only tries to take
	heap_orphan_released(now, 0, HEAP_LOCK_WAIT);
	if (UNEXPECTED(atomic_load_explicit(&global_heap_blocks_left, memory_order_relaxed)))
		heap_orphaned_flush_left(0);
	page_orphan_sweep_lists();
	page_orphan_empty_trim();
	shared_decommit_end();
}

//! Release the memory of every free page of the heap, whatever the decommit configuration, retain counts and
//  decommit windows, after collecting the blocks other threads freed and retiring the pages left without used blocks.
//  The pages of spans committing on demand are decommitted in batches first, one call per run of contiguous pages,
//  then the memory of the pages left committed is released one by one. Pages still committed after that, purged or
//  refusing decommit, stay at the head of the free list, ahead of the decommitted ones. Then unmaps every cached huge
//  block mapping and decommits every shared free page, both shared by all heaps
static void
heap_trim(heap_t* heap) {
	if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
		heap_collect_pending_pages(heap);
	heap_collect_thread_free(heap);
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
		heap_collect_size_class(heap, iclass);
	for (uint32_t itype = 0; itype < 4; ++itype) {
		heap_page_free_decommit(heap, itype, 0);
		page_t* committed = 0;
		page_t* committed_tail = 0;
		page_t* decommitted = 0;
		page_t* decommitted_tail = 0;
		page_t* page = heap->page_free[itype];
		while (page) {
			page_t* next = page->next;
			int was_decommitted = (page->is_decommitted != 0);
			page_trim_memory(page);
			page->gave_up_memory = 0;
			page->next = 0;
			if (page->is_decommitted) {
				if (!was_decommitted)
					heap_page_free_commit_dec(heap, itype);
				if (decommitted_tail)
					decommitted_tail->next = page;
				else
					decommitted = page;
				decommitted_tail = page;
			} else {
				if (committed_tail)
					committed_tail->next = page;
				else
					committed = page;
				committed_tail = page;
			}
			page = next;
		}
		if (committed_tail) {
			committed_tail->next = decommitted;
			heap->page_free_tail[itype] = decommitted_tail ? decommitted_tail : committed_tail;
		} else {
			committed = decommitted;
			heap->page_free_tail[itype] = decommitted_tail;
		}
		heap->page_free[itype] = committed;
		heap->page_free_overflow_ms[itype] = 0;
		heap->page_free_low[itype] = heap->page_free_commit_count[itype];
	}
	shared_memory_trim();
}

//! An invalid policy or the policy the heap has changes nothing. A running decommit window ends without
//  decommitting, then the default policy starts a new window for the free pages beyond the retain count and the
//  immediate policy decommits them at once
static void
heap_set_decommit_policy(heap_t* heap, int policy) {
	if ((policy < RPMALLOC_DECOMMIT_DEFAULT) || (policy > RPMALLOC_DECOMMIT_IMMEDIATE) ||
	    (policy == (int)heap_decommit_policy(heap)))
		return;
	heap->policy = (uint8_t)((heap->policy & ~3U) | (unsigned int)policy);
	uint64_t now = monotonic_time_ms();
	for (uint32_t itype = 0; itype < 4; ++itype) {
		heap->page_free_overflow_ms[itype] = 0;
		if ((policy == RPMALLOC_DECOMMIT_IMMEDIATE) &&
		    (heap->page_free_commit_count[itype] > global_page_free_retain[itype]))
			heap_page_free_decommit(heap, itype, global_page_free_retain[itype]);
		uint32_t count = heap->page_free_commit_count[itype];
		heap->page_free_low[itype] = count;
		if ((policy == RPMALLOC_DECOMMIT_DEFAULT) && (count > global_page_free_retain[itype]))
			heap->page_free_overflow_ms[itype] = heap_window_ms(now);
	}
}

//! Collect the memory a heap holds without using it. A heap whose thread stops allocating keeps the free blocks of the
//  pages it last allocated from in its local free lists, and the blocks other threads freed into its available pages
//  in their thread free lists, both counted as used by the pages. A page whose blocks are all in those lists is
//  retired, even the last available page of its size class, kept otherwise only to spare an allocating thread
//  reinitializing it. Free pages beyond the retain count are decommitted for the small and medium-small page types,
//  every free page for the medium-large and large ones, as a retained one holds the memory of up to the largest block
static void
heap_collect_unused(heap_t* heap, uint64_t now) {
	(void)sizeof(now);
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_collect(now);
#endif
#if PAGE_SHARE_DELAY_MS
	page_shared_sweep(now, SIZE_MAX);
#endif
	// The pages the collect frees are decommitted below, all in one go, not given up to other threads while it runs
	heap->orphaning = 1;
	if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
		heap_collect_pending_pages(heap);
	heap_collect_thread_free(heap);
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass)
		heap_collect_size_class(heap, iclass);
	heap->orphaning = 0;
	for (uint32_t itype = 0; itype < 4; ++itype) {
		if (global_page_free_overflow[itype] == 0xFFFFFFFFU)
			continue;
		heap->page_free_overflow_ms[itype] = 0;
		uint32_t retain = (itype >= PAGE_MEDIUM_LARGE) ? 0 : global_page_free_retain[itype];
		if (heap->page_free_commit_count[itype] > retain)
			heap_page_free_decommit(heap, itype, retain);
		heap->page_free_low[itype] = heap->page_free_commit_count[itype];
	}
#if PAGE_SHARE_DELAY_MS
	page_shared_trim();
#endif
}

//! Collect the blocks other threads freed into the full pages of the heap, so the pages they emptied are free, and
//  decommit the free pages beyond the retain count without waiting for a decommit window. Unlike heap_collect_unused,
//  leaves the local free lists and the last available page of each size class to the next allocations
static void
heap_collect(heap_t* heap, uint64_t now) {
	(void)sizeof(now);
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_collect(now);
#endif
#if PAGE_SHARE_DELAY_MS
	page_shared_sweep(now, SIZE_MAX);
#endif
	// See heap_collect_unused
	heap->orphaning = 1;
	if (atomic_load_explicit(&heap->page_pending, memory_order_relaxed))
		heap_collect_pending_pages(heap);
	heap_collect_thread_free(heap);
	heap->orphaning = 0;
	for (uint32_t itype = 0; itype < 4; ++itype) {
		if (global_page_free_overflow[itype] == 0xFFFFFFFFU)
			continue;
		heap->page_free_overflow_ms[itype] = 0;
		if (heap->page_free_commit_count[itype] > global_page_free_retain[itype])
			heap_page_free_decommit(heap, itype, global_page_free_retain[itype]);
	}
#if PAGE_SHARE_DELAY_MS
	// The decommitted pages lowered the bound of the shared pages
	page_shared_trim();
#endif
}

//! Unmap the cached huge block mappings and decommit the shared free pages left unused past their delay, and the orphan
//  pages whose blocks were all freed. They belong to no heap, a collect of any thread and a reap finding no heap to
//  reap do this too, as they can be the only calls a program makes while it is idle
static void
shared_memory_collect(uint64_t now) {
#if HUGE_CACHE_SLOT_COUNT
	huge_cache_collect(now);
#endif
#if PAGE_SHARE_DELAY_MS
	page_shared_sweep(now, SIZE_MAX);
#endif
	page_orphan_collect(now);
}

//! The free chain is pushed before the heap check, a thread with the fallback heap can hold one. A retired configured
//  heap is swept by any thread that gets the heap lock without waiting, see heap_retired_collect
extern void
rpmalloc_thread_collect(void) {
	thread_free_chain_flush(&global_thread);
#if RPMALLOC_FIRST_CLASS_HEAPS
	if (UNEXPECTED(atomic_load_explicit(&global_heap_queued, memory_order_relaxed) & 4U))
		heap_retired_collect();
#endif
	heap_t* heap = get_thread_heap();
	uint64_t now = monotonic_time_ms();
	if (heap == global_heap_default) {
		shared_memory_collect(now);
		return;
	}
	heap_collect(heap, now);
	page_orphan_collect(now);
}

extern void
rpmalloc_thread_collect_unused(void) {
	thread_free_chain_flush(&global_thread);
#if RPMALLOC_FIRST_CLASS_HEAPS
	if (UNEXPECTED(atomic_load_explicit(&global_heap_queued, memory_order_relaxed) & 4U))
		heap_retired_collect();
#endif
	heap_t* heap = get_thread_heap();
	uint64_t now = monotonic_time_ms();
	if (heap == global_heap_default) {
		shared_memory_collect(now);
		return;
	}
	heap_collect_unused(heap, now);
	page_orphan_collect(now);
}

void
rpmalloc_thread_set_decommit_policy(int policy) {
	heap_t* heap = get_thread_heap();
	if (heap->id == 0) {
		rpmalloc_thread_initialize();
		heap = get_thread_heap();
		if (heap->id == 0)
			return;
	}
	heap_set_decommit_policy(heap, policy);
}

void
rpmalloc_thread_trim(void) {
	thread_free_chain_flush(&global_thread);
#if RPMALLOC_FIRST_CLASS_HEAPS
	if (UNEXPECTED(atomic_load_explicit(&global_heap_queued, memory_order_relaxed) & 4U))
		heap_retired_collect();
#endif
	heap_t* heap = get_thread_heap();
	if (heap == global_heap_default) {
		shared_memory_trim();
		return;
	}
	heap_trim(heap);
}

#ifndef HEAP_REAP_LIMIT
//! Most idle heaps one rpmalloc_reap_idle_heaps call reaps, the rest wait for the next call
#define HEAP_REAP_LIMIT 64
#endif

//! Check if other threads freed blocks into the available pages of a heap the calling thread holds
static int
heap_has_available_thread_free(heap_t* heap) {
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		for (page_t* page = heap->page_available[iclass]; page; page = page->next) {
			unsigned long long token = atomic_load_explicit(&page->thread_free, memory_order_relaxed);
			if ((token >> 32ULL) & THREAD_FREE_COUNT_MASK)
				return 1;
		}
	}
	return 0;
}

//! Check if a heap the calling thread holds was used since its last reap, by its thread or by other threads freeing
//  into its pages
static int
heap_reap_pending(heap_t* heap) {
	return (heap->activity != heap->reaped_activity) || heap_has_thread_free(heap) ||
	       atomic_load_explicit(&heap->page_pending, memory_order_relaxed) || heap_has_available_thread_free(heap);
}

//! The calling thread heap is in use, so it only gets heap_collect, and it is not counted: its thread runs the reaps,
//  the next reap would always find it used. Each other idle heap is claimed (HEAP_STATE_REAPING) before its fields are
//  read, as its thread writes them while using it. The heap lock guards only the walk of the used list, a heap is
//  checked and reaped without it as a reap scans pages and makes system calls. A claimed heap stays in the list, as
//  its thread must take it back before releasing it, waiting for the reap of its own heap only. A heap reaped or
//  found with nothing to reap within min_idle_ms is skipped before the scan of its pages, as a caller reaping in
//  steps walks the heaps again. The reap sets idle_activity too, the pages it retires are activity of the heap, not
//  of its thread: a thread woken without work keeps its idle time. The memory no heap holds is collected by every
//  call, also once the idle heaps have nothing left to reap
extern size_t
rpmalloc_reap_idle_heaps(unsigned int min_idle_ms, unsigned int max_heaps) {
	thread_free_chain_flush(&global_thread);
	uint64_t now = monotonic_time_ms();
	if ((max_heaps == 0) || (max_heaps > HEAP_REAP_LIMIT))
		max_heaps = HEAP_REAP_LIMIT;
	heap_t* self = get_thread_heap();
	if ((self != global_heap_default) && !self->first_class &&
	    (!self->reap_ms || ((now >= self->reap_ms) && ((now - self->reap_ms) >= min_idle_ms))) &&
	    heap_reap_pending(self)) {
		heap_collect(self, now);
		self->reaped_activity = self->activity;
		self->reap_ms = now;
	}
	size_t count = 0;
	heap_lock_acquire();
	heap_t* heap = global_heap_used;
	while (heap && (count < max_heaps)) {
		unsigned int state = HEAP_STATE_IDLE;
		if ((atomic_load_explicit(&heap->idle_state, memory_order_relaxed) != HEAP_STATE_IDLE) ||
		    !atomic_compare_exchange_strong_explicit(&heap->idle_state, &state, HEAP_STATE_REAPING,
		                                             memory_order_acquire, memory_order_relaxed)) {
			heap = heap->next;
			continue;
		}
		uint64_t since = heap->idle_ms;
		uint64_t reaped = heap->reap_ms;
		int due = (since <= now) && ((now - since) >= min_idle_ms) &&
		          (!reaped || ((reaped <= now) && ((now - reaped) >= min_idle_ms)));
		if (!due) {
			atomic_store_explicit(&heap->idle_state, HEAP_STATE_IDLE, memory_order_release);
			heap = heap->next;
			continue;
		}
		heap_lock_release();
		if (heap_reap_pending(heap)) {
			heap_collect_unused(heap, now);
			heap->reaped_activity = heap->activity;
			heap->idle_activity = heap->activity;
			++count;
		}
		heap->reap_ms = now;
		heap_lock_acquire();
		heap_t* next = heap->next;
		atomic_store_explicit(&heap->idle_state, HEAP_STATE_IDLE, memory_order_release);
		heap = next;
	}
	heap_lock_release();
	shared_memory_collect(now);
	return count;
}

//! The blocks of the heap local free lists are counted from the lists, as their pages count them as used. The heap
//  counts its live huge blocks, which only a heap without an owner thread tracks in a list
void
rpmalloc_thread_statistics(rpmalloc_thread_statistics_t* stats) {
	memset(stats, 0, sizeof(rpmalloc_thread_statistics_t));
#if ENABLE_STATISTICS
	heap_t* heap = get_thread_heap();
	if (heap->id == 0)
		return;

	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		size_t block_size = global_size_class[iclass].block_size;
		size_t free_count = 0;
		for (block_t* block = heap->local_free[iclass]; block; block = block->next)
			++free_count;
		for (page_t* page = heap->page_available[iclass]; page; page = page->next)
			free_count += (size_t)(page->block_count - page->block_used);
		stats->sizecache += free_count * block_size;

		stats->size_use[iclass].alloc_current = (size_t)heap->size_use[iclass].alloc_current;
		stats->size_use[iclass].alloc_peak = (size_t)heap->size_use[iclass].alloc_peak;
		stats->size_use[iclass].alloc_total = (size_t)heap->size_use[iclass].alloc_total;
		stats->size_use[iclass].free_total = (size_t)heap->size_use[iclass].free_total;
	}

	static const size_t page_type_size[4] = {SMALL_PAGE_SIZE, MEDIUM_SMALL_PAGE_SIZE, MEDIUM_LARGE_PAGE_SIZE,
	                                         LARGE_PAGE_SIZE};
	for (uint32_t itype = 0; itype < 4; ++itype)
		stats->spancache += (size_t)heap->page_free_commit_count[itype] * page_type_size[itype];

	for (uint32_t itype = 0; itype < 4; ++itype) {
		size_t current = heap->span_partial[itype] ? 1 : 0;
		for (span_t* span = heap->span_full; span; span = span->next)
			current += ((uint32_t)span->page_type == itype) ? 1 : 0;
		stats->span_use[itype].current = current;
		stats->span_use[itype].map_calls = (size_t)heap->span_map_calls[itype];
	}
	stats->span_use[PAGE_HUGE].current = atomic_load_explicit(&heap->huge_block_count, memory_order_relaxed);
	stats->span_use[PAGE_HUGE].map_calls = (size_t)heap->span_map_calls[PAGE_HUGE];
#endif
}

//! The per heap counters are summed over the heaps in use while their threads may update them, a best effort snapshot.
//  The leak detection walks the heap lists, which threads change under the heap lock, so it is read in the lock and
//  printed after. Its count is off while an orphan pass moves the blocks of released heaps, which does not hold the
//  lock
void
rpmalloc_dump_statistics(void* file) {
#if ENABLE_STATISTICS
	fprintf(file, "Mapped pages:        %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.page_mapped, memory_order_relaxed));
	fprintf(file, "Mapped pages (peak): %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.page_mapped_peak, memory_order_relaxed));
	fprintf(file, "Active pages:        %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.page_active, memory_order_relaxed));
	fprintf(file, "Active pages (peak): %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.page_active_peak, memory_order_relaxed));
	fprintf(file, "Pages committed:     %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.page_commit, memory_order_relaxed));
	fprintf(file, "Pages decommitted:   %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.page_decommit, memory_order_relaxed));
	fprintf(file, "Huge bytes:          %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.huge_alloc, memory_order_relaxed));
	fprintf(file, "Huge bytes (peak):   %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.huge_alloc_peak, memory_order_relaxed));
	fprintf(file, "Heaps in use:        %llu\n",
	        (unsigned long long)atomic_load_explicit(&global_statistics.heap_count, memory_order_relaxed));

	heap_size_use_t size_use[SIZE_CLASS_COUNT];
	memset(size_use, 0, sizeof(size_use));
	uint64_t span_map_calls[5];
	memset(span_map_calls, 0, sizeof(span_map_calls));
	heap_lock_acquire();
#if ENABLE_LEAK_DETECTION
	long long outstanding = statistics_outstanding_blocks() - statistics_pending_deferred_blocks();
#endif
	for (heap_t* heap = global_heap_used; heap; heap = heap->next) {
		for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
			size_use[iclass].alloc_current += heap->size_use[iclass].alloc_current;
			size_use[iclass].alloc_peak += heap->size_use[iclass].alloc_peak;
			size_use[iclass].alloc_total += heap->size_use[iclass].alloc_total;
			size_use[iclass].free_total += heap->size_use[iclass].free_total;
		}
		for (uint32_t itype = 0; itype < 5; ++itype)
			span_map_calls[itype] += heap->span_map_calls[itype];
	}
	heap_lock_release();
#if ENABLE_LEAK_DETECTION
	fprintf(file, "Outstanding blocks:  %lld\n", outstanding);
#endif

	fprintf(file, "SizeClass  CurAlloc PeakAlloc  TotAlloc   TotFree BlockSize\n");
	for (uint32_t iclass = 0; iclass < SIZE_CLASS_COUNT; ++iclass) {
		if (!size_use[iclass].alloc_total)
			continue;
		fprintf(file, "%9u %9d %9d %9d %9d %9u\n", iclass, size_use[iclass].alloc_current, size_use[iclass].alloc_peak,
		        size_use[iclass].alloc_total, size_use[iclass].free_total, global_size_class[iclass].block_size);
	}
	fprintf(file, "PageType  MapCalls\n");
	for (uint32_t itype = 0; itype < 5; ++itype) {
		if (!span_map_calls[itype])
			continue;
		fprintf(file, "%8u %9llu\n", itype, (unsigned long long)span_map_calls[itype]);
	}
#else
	(void)sizeof(file);
#endif
}

void
rpmalloc_global_statistics(rpmalloc_global_statistics_t* stats) {
#if ENABLE_STATISTICS
	stats->mapped =
	    global_config.page_size * atomic_load_explicit(&global_statistics.page_mapped, memory_order_relaxed);
	stats->mapped_peak =
	    global_config.page_size * atomic_load_explicit(&global_statistics.page_mapped_peak, memory_order_relaxed);
	stats->committed =
	    global_config.page_size * atomic_load_explicit(&global_statistics.page_commit, memory_order_relaxed);
	stats->decommitted =
	    global_config.page_size * atomic_load_explicit(&global_statistics.page_decommit, memory_order_relaxed);
	stats->active =
	    global_config.page_size * atomic_load_explicit(&global_statistics.page_active, memory_order_relaxed);
	stats->active_peak =
	    global_config.page_size * atomic_load_explicit(&global_statistics.page_active_peak, memory_order_relaxed);
	stats->huge_alloc = atomic_load_explicit(&global_statistics.huge_alloc, memory_order_relaxed);
	stats->huge_alloc_peak = atomic_load_explicit(&global_statistics.huge_alloc_peak, memory_order_relaxed);
	stats->heap_count = atomic_load_explicit(&global_statistics.heap_count, memory_order_relaxed);
#else
	memset(stats, 0, sizeof(rpmalloc_global_statistics_t));
#endif
}

#if RPMALLOC_FIRST_CLASS_HEAPS

//! The heap must hold no block, or rpmalloc_heap_free_all would free blocks allocated before the acquire, so
//  heap_allocate(1) never returns a released heap with live blocks. A zero owner thread makes the caller of the heap
//  functions its owner. Unless the allocator is initialized the caller initializes it or waits for it, as in
//  rpmalloc_thread_initialize. Returns null if the initialization fails or the heap block cannot be mapped
rpmalloc_heap_t*
rpmalloc_heap_acquire(void) {
	if ((atomic_load_explicit(&global_rpmalloc_init_state, memory_order_acquire) != RPMALLOC_INIT_DONE) &&
	    (rpmalloc_initialize(0) != 0))
		return 0;
	heap_t* heap = heap_allocate(1);
	if (UNEXPECTED(heap == 0))
		return 0;
	heap->owner_thread = 0;
	heap->first_class = 1;
	return heap;
}

//! The heap is acquired before the configuration entry, as the acquire can initialize rpmalloc, which mapping the
//  entry block needs. A released heap reused without blocks can still hold spans mapped with the global memory
//  interface and no page name, they are taken under the heap lock as the entry is linked and unmapped once it is
//  dropped (see heap_free_all_take_spans), so the heap maps its spans with its own
rpmalloc_heap_t*
rpmalloc_heap_acquire_ex(const rpmalloc_heap_config_t* config) {
	if (!config || (!config->memory_interface && !config->page_name))
		return rpmalloc_heap_acquire();
	if (config->memory_interface &&
	    (!config->memory_interface->memory_map || !config->memory_interface->memory_unmap)) {
		errno = EINVAL;
		return 0;
	}
	heap_t* heap = rpmalloc_heap_acquire();
	if (UNEXPECTED(heap == 0))
		return 0;
	heap_config_entry_t* entry = heap_config_entry_allocate();
	if (UNEXPECTED(entry == 0)) {
		rpmalloc_heap_release(heap);
		return 0;
	}
	entry->heap = heap;
	entry->memory_interface = config->memory_interface;
	entry->page_name = config->page_name;
	heap->first_class = 1 | HEAP_CONFIGURED;
	heap_lock_acquire();
	span_t* unmap = heap_has_spans(heap) ? heap_free_all_take_spans(heap) : 0;
	entry->next = global_heap_config;
	global_heap_config = entry;
	heap_lock_release();
	span_chain_unmap(unmap);
	return heap;
}

//! Stop tracking the huge blocks of a first class heap that is released or becomes the heap of a thread. Any thread
//  can then free them, so the frees must not update the span list of the heap, and rpmalloc_heap_free_all no longer
//  frees them. While unmap_on_finalize is set the list joins the global huge span list whole. A released heap also
//  stops counting them in its statistics, unread once released, so it is handed to the next first class request as
//  holding no block
static void
heap_untrack_huge_spans(heap_t* heap, int release) {
#if !ENABLE_OVERRIDE
	uint32_t global_tracked = (global_config.unmap_on_finalize != 0);
	span_t* last = 0;
#endif
	for (span_t* span = heap->span_huge; span; span = span->next) {
		page_t* page = span_get_huge_page(span);
		page->is_tracked = 0;
#if !ENABLE_OVERRIDE
		page->is_global_tracked = global_tracked;
		last = span;
#endif
#if RPMALLOC_HEAP_STATISTICS
		if (release) {
			_rpmalloc_span_stat_huge_sub(span, mapped_size, span->mapped_size);
#if ENABLE_DECOMMIT
			_rpmalloc_span_stat_huge_sub(span, committed_size, span_huge_committed(span));
#else
			_rpmalloc_span_stat_huge_sub(span, committed_size, span->mapped_size);
#endif
			_rpmalloc_span_stat_huge_sub(span, allocated_size, (size_t)span->page_size * (size_t)span->page_request);
			page->huge_stats_detached = 1;
		}
#else
		(void)sizeof(release);
#endif
	}
#if !ENABLE_OVERRIDE
	if (last && global_tracked)
		span_huge_global_link(heap->span_huge, last);
#endif
	heap->span_huge = 0;
}

//! The heap calls return early for the internal heaps (id 0), the fallback heap and the orphan heap, which
//  rpmalloc_get_heap_for_ptr returns for a block of an exited thread whose pages are orphaned. Released, the orphan
//  heap would become the heap of the next thread, which then fails every allocation
void
rpmalloc_heap_release(rpmalloc_heap_t* heap) {
	if (heap && heap->id) {
		HEAP_USE_ENTER(heap);
		heap_untrack_huge_spans(heap, 1);
		HEAP_USE_LEAVE(heap);
		heap_release_trim(heap);
	}
}

RPMALLOC_ALLOCATOR ENTRY_ALIGNED void*
rpmalloc_heap_alloc(rpmalloc_heap_t* heap, size_t size) {
	HEAP_USE_ENTER(heap);
	void* block = heap_allocate_block(heap, size, 0);
	HEAP_USE_LEAVE(heap);
	return block;
}

RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_alloc(rpmalloc_heap_t* heap, size_t alignment, size_t size) {
	HEAP_USE_ENTER(heap);
	void* block = heap_allocate_block_aligned(heap, alignment, size, 0);
	HEAP_USE_LEAVE(heap);
	return block;
}

RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_zalloc(rpmalloc_heap_t* heap, size_t alignment, size_t size) {
	HEAP_USE_ENTER(heap);
	void* block = heap_allocate_block_aligned(heap, alignment, size, 1);
	HEAP_USE_LEAVE(heap);
	return block;
}

RPMALLOC_ALLOCATOR void*
rpmalloc_heap_calloc(rpmalloc_heap_t* heap, size_t num, size_t size) {
	size_t total;
	if (size_mul_overflow(num, size, &total)) {
		errno = ENOMEM;
		return 0;
	}
	HEAP_USE_ENTER(heap);
	void* block = heap_allocate_block(heap, total, total);
	HEAP_USE_LEAVE(heap);
	return block;
}

extern inline RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_calloc(rpmalloc_heap_t* heap, size_t alignment, size_t num, size_t size) {
	size_t total;
	if (size_mul_overflow(num, size, &total))
		return aligned_calloc_overflow(alignment);
	HEAP_USE_ENTER(heap);
	void* block = heap_allocate_block_aligned(heap, alignment, total, 1);
	HEAP_USE_LEAVE(heap);
	return block;
}

RPMALLOC_ALLOCATOR void*
rpmalloc_heap_realloc(rpmalloc_heap_t* heap, void* ptr, size_t size, unsigned int flags) {
	HEAP_USE_ENTER(heap);
	void* block = heap_reallocate_block(heap, ptr, size, 0, flags);
	HEAP_USE_LEAVE(heap);
	return block;
}

RPMALLOC_ALLOCATOR void*
rpmalloc_heap_aligned_realloc(rpmalloc_heap_t* heap, void* ptr, size_t alignment, size_t size, unsigned int flags) {
	HEAP_USE_ENTER(heap);
	void* block = heap_reallocate_block_aligned(heap, ptr, alignment, size, 0, flags);
	HEAP_USE_LEAVE(heap);
	return block;
}

//! A first class heap without an owner thread is owned by the caller. The heap of a thread is owned by that thread
//  only, so for it, as for a null heap, the free checks ownership against the calling thread heap
ENTRY_ALIGNED void
rpmalloc_heap_free(rpmalloc_heap_t* heap, void* ptr) {
	if (UNEXPECTED(ptr == 0))
		return;
	HEAP_USE_ENTER(heap);
	block_deallocate_heap(ptr, (heap && !heap->owner_thread) ? heap : 0);
	HEAP_USE_LEAVE(heap);
}

void
rpmalloc_heap_free_all(rpmalloc_heap_t* heap) {
	if (!heap || !heap->id)
		return;
	HEAP_USE_ENTER(heap);
	heap_free_all(heap);
	HEAP_USE_LEAVE(heap);
}

void
rpmalloc_heap_set_decommit_policy(rpmalloc_heap_t* heap, int policy) {
	if (!heap || !heap->id)
		return;
	HEAP_USE_ENTER(heap);
	heap_set_decommit_policy(heap, policy);
	HEAP_USE_LEAVE(heap);
}

void
rpmalloc_heap_set_huge_pages(rpmalloc_heap_t* heap, int mode) {
	if (!heap || !heap->id || (mode < RPMALLOC_HUGE_PAGES_DEFAULT) || (mode > RPMALLOC_HUGE_PAGES_OFF))
		return;
	HEAP_USE_ENTER(heap);
	heap->policy = (uint8_t)((heap->policy & 3U) | ((unsigned int)mode << 2));
	HEAP_USE_LEAVE(heap);
}

void
rpmalloc_heap_trim(rpmalloc_heap_t* heap) {
	if (!heap || !heap->id)
		return;
	HEAP_USE_ENTER(heap);
	heap_trim(heap);
	HEAP_USE_LEAVE(heap);
}

void
rpmalloc_heap_reset(rpmalloc_heap_t* heap) {
	if (!heap || !heap->id)
		return;
	rpmalloc_assert(!heap->owner_thread, "Heap reset of the heap of a thread");
	HEAP_USE_ENTER(heap);
	heap_reset(heap);
	HEAP_USE_LEAVE(heap);
}

struct rpmalloc_heap_statistics_t
rpmalloc_heap_statistics(rpmalloc_heap_t* heap) {
#if RPMALLOC_HEAP_STATISTICS
	if (heap) {
		struct rpmalloc_heap_statistics_t stats;
		stats.allocated_size =
		    heap->stats.allocated_size + atomic_load_explicit(&heap->stats.huge_allocated_size, memory_order_relaxed);
		stats.committed_size =
		    heap->stats.committed_size + atomic_load_explicit(&heap->stats.huge_committed_size, memory_order_relaxed);
		stats.mapped_size =
		    heap->stats.mapped_size + atomic_load_explicit(&heap->stats.huge_mapped_size, memory_order_relaxed);
		return stats;
	}
#endif
	(void)sizeof(heap);
	struct rpmalloc_heap_statistics_t stats = {0};
	return stats;
}

//! A null heap leaves the thread with the fallback heap, as a thread that has not allocated yet, so its next
//  allocation takes a thread heap. The switch is a flush point of the free chain
extern inline void
rpmalloc_heap_thread_set_current(rpmalloc_heap_t* heap) {
	if (heap && !heap->id)
		return;
	if (global_thread.idle_heap)
		heap_idle_attach(global_thread.idle_heap);
	heap_t* next_heap = heap ? heap : global_heap_default;
	heap_t* prev_heap = get_thread_heap();
	if (prev_heap != next_heap) {
		thread_free_chain_release();
		if (next_heap != global_heap_default) {
			HEAP_USE_ENTER(next_heap);
			heap_untrack_huge_spans(next_heap, 0);
			HEAP_USE_LEAVE(next_heap);
		}
		set_thread_heap(next_heap);
		if (prev_heap != global_heap_default)
			heap_release_trim(prev_heap);
	}
}

rpmalloc_heap_t*
rpmalloc_get_heap_for_ptr(void* ptr) {
	span_t* span = (span_t*)((uintptr_t)ptr & SPAN_MASK);
	if (span)
		return block_get_page(ptr)->heap;
	return 0;
}

#endif

#include "malloc.c"
