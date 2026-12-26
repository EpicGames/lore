/* malloc.c  -  Memory allocator  -  2016 Mattias Jansson
 *
 * SPDX-FileCopyrightText: 2016 Mattias Jansson
 * SPDX-License-Identifier: Unlicense OR MIT
 *
 * This library provides a cross-platform lock free thread caching malloc implementation in C11.
 * The latest source code is always available at
 *
 * https://github.com/mjansson/rpmalloc
 *
 * This library is put in the public domain; you can redistribute it and/or modify it without any
 * restrictions. Or, if you choose, you can use it under the MIT license.
 *
 */

/* clang-format off */

//
// This file provides overrides for the standard library malloc entry points for C and new/delete operators for C++
// It also provides automatic initialization/finalization of process and threads
//

#if defined(__TINYC__)
#include <sys/types.h>
#endif

#if (defined(__GNUC__) || defined(__clang__))
#pragma GCC visibility push(default)
#endif

#define USE_IMPLEMENT 1
#define USE_INTERPOSE 0
#define USE_ALIAS 0

#if defined(__APPLE__)
#undef USE_INTERPOSE
#define USE_INTERPOSE 1

typedef struct interpose_t {
	void* new_func;
	void* orig_func;
} interpose_t;

#define MAC_INTERPOSE_PAIR(newf, oldf) 	{ (void*)newf, (void*)oldf }
#define MAC_INTERPOSE_SINGLE(newf, oldf) \
__attribute__((used)) static const interpose_t macinterpose##newf##oldf \
__attribute__ ((section("__DATA, __interpose"))) = MAC_INTERPOSE_PAIR(newf, oldf)

#endif

#if !defined(_WIN32) && !defined(__APPLE__)
#undef USE_IMPLEMENT
#undef USE_ALIAS
#define USE_IMPLEMENT 0
#define USE_ALIAS 1
#endif

#ifdef _MSC_VER
#pragma warning (disable : 4100)
#undef malloc
#undef free
#undef calloc
#endif

#if ENABLE_OVERRIDE

typedef struct rp_nothrow_t { int __dummy; } rp_nothrow_t;

#if USE_INTERPOSE || USE_ALIAS

static void* rpmalloc_nothrow(size_t size, rp_nothrow_t t) { (void)sizeof(t); return rpmalloc(size); }
static void* rpaligned_alloc_reverse(size_t size, size_t align) { return rpaligned_alloc(align, size); }
static void* rpaligned_alloc_reverse_nothrow(size_t size, size_t align, rp_nothrow_t t) { (void)sizeof(t); return rpaligned_alloc(align, size); }
static ENTRY_ALIGNED void rpfree_size(void* p, size_t size) { (void)sizeof(size); rpfree(p); }
static ENTRY_ALIGNED void rpfree_aligned(void* p, size_t align) { (void)sizeof(align); rpfree(p); }
static ENTRY_ALIGNED void rpfree_size_aligned(void* p, size_t size, size_t align) { (void)sizeof(size); (void)sizeof(align); rpfree(p); }
static void rpfree_nothrow(void* p, rp_nothrow_t t) { (void)sizeof(t); rpfree(p); }
static void rpfree_aligned_nothrow(void* p, size_t align, rp_nothrow_t t) { (void)sizeof(align); (void)sizeof(t); rpfree(p); }

#endif

// Initialize the allocator unless done, for the functions reading the page size, which can be the first call into the
// allocator of the process
static void
rpoverride_initialize(void) {
	if (UNEXPECTED(atomic_load_explicit(&global_rpmalloc_init_state, memory_order_acquire) != RPMALLOC_INIT_DONE))
		rpmalloc_initialize(0);
}

// The alignment of valloc and pvalloc, the system page as with glibc, initializing the allocator first as valloc or
// pvalloc can be the first allocation of the process. With huge pages os_page_size is the huge page size, an alignment
// the aligned allocation refuses
static size_t
rpvalloc_page_size(void) {
	rpoverride_initialize();
	return os_system_page_size;
}

extern inline void* RPMALLOC_CDECL rpvalloc(size_t size) {
	return rpaligned_alloc(rpvalloc_page_size(), size);
}

// A size above HUGE_BLOCK_SIZE_LIMIT fails before the rounding up to the page size, which would wrap around
extern inline void* RPMALLOC_CDECL
rppvalloc(size_t size) {
	if (size > HUGE_BLOCK_SIZE_LIMIT) {
		errno = ENOMEM;
		return 0;
	}
	const size_t page_size = rpvalloc_page_size();
	const size_t aligned_size = ((size + page_size - 1) / page_size) * page_size;
	return rpaligned_alloc(page_size, aligned_size);
}

extern inline void* RPMALLOC_CDECL
rpreallocarray(void* ptr, size_t count, size_t size) {
	size_t total;
	if (size_mul_overflow(count, size, &total)) {
		errno = ENOMEM;
		return 0;
	}
	return rprealloc(ptr, total);
}

// Failure of reallocf, which frees the block keeping the errno of the failed reallocation. Out of line, so the
// reallocation of reallocf saves no more registers than the call it makes
static NOINLINE void*
rpreallocf_fail(void* ptr) {
	int error = errno;
	rpfree(ptr);
	errno = error;
	return 0;
}

// Reallocation of reallocf for a block that does not fit, which frees the block when it fails. Out of line, so the fit
// path of reallocf saves no registers
static NOINLINE void*
rpreallocf_move(void* ptr, size_t size) {
	void* block = heap_reallocate_block(get_thread_heap(), ptr, size, 0, 0);
	if (UNEXPECTED(!block && ptr))
		return rpreallocf_fail(ptr);
	return block;
}

// The reallocf of the BSDs and Apple platforms, a reallocation that frees the block and returns null when it fails, so
// a caller assigning the result to its only pointer to the block does not leak it. A null block is an allocation, and
// a size of zero reallocates as realloc does, keeping a block that fits, so the block is only freed on a failure. A
// block that fits is returned as rprealloc returns it: a page with blocks realigned past their block start takes the
// heap path, which measures the space from the pointer to the end of its block
extern inline void* RPMALLOC_CDECL
rpreallocf(void* ptr, size_t size) {
	if (EXPECTED(ptr != 0)) {
		page_t* page = block_get_page(ptr);
		if (EXPECTED((page->page_type <= PAGE_LARGE) && ((size_t)page->block_size >= size) &&
		             !atomic_load_explicit(&page->has_realigned, memory_order_relaxed)))
			return ptr;
	}
	return rpreallocf_move(ptr, size);
}

// The size an allocation of the given size by the calling thread rounds up to, the usable size of a new block of that
// size. A huge size is rounded up as its mapping is, to the page size or, for the transparent huge pages of the heap,
// to the huge page size where that adds at most an eighth, so the allocator is initialized first, as this can be the
// first call into it. A size above HUGE_BLOCK_SIZE_LIMIT, which every allocation fails, is returned as it is, the
// rounding up would wrap around. A size up to 1KiB takes its size class as the allocation does
extern inline size_t RPMALLOC_CDECL
rpmalloc_good_size(size_t size) {
	if (size <= (SMALL_GRANULARITY * 64))
		return global_size_class[get_size_class_tiny(size)].block_size;
	if (size > HUGE_BLOCK_SIZE_LIMIT)
		return size;
	uint32_t size_class = get_size_class(size);
	if (size_class < SIZE_CLASS_COUNT)
		return global_size_class[size_class].block_size;
	rpoverride_initialize();
	int thp = ((heap_huge_advice(get_thread_heap()) & HUGE_ADVICE_THP) != 0);
	return get_huge_aligned_size(size + HUGE_HEADER_SIZE, thp) - HUGE_HEADER_SIZE;
}

extern inline int RPMALLOC_CDECL
rpreallocarr(void* ptrp, size_t count, size_t size) {
	if (!ptrp || !size) {
		errno = EINVAL;
		return EINVAL;
	}
	size_t total;
#if defined(__GNUC__) || defined(__clang__)
	if (__builtin_mul_overflow(count, size, &total)) {
		errno = EOVERFLOW;
		return EOVERFLOW;
	}
#else
	total = count * size;
	if ((total / size) != count) {
		errno = EOVERFLOW;
		return EOVERFLOW;
	}
#endif
	void** op = (void**)ptrp;
	if (total == 0) {
		rpfree(*op);
		*op = 0;
		return 0;
	}
	void* newp = rprealloc(*op, total);
	if (!newp) {
		errno = ENOMEM;
		return ENOMEM;
	}
	*op = newp;
	return 0;
}

#if USE_IMPLEMENT

extern inline ENTRY_ALIGNED void* RPMALLOC_CDECL malloc(size_t size) { return rpmalloc(size); }
extern inline ENTRY_ALIGNED void* RPMALLOC_CDECL calloc(size_t count, size_t size) { return rpcalloc(count, size); }
extern inline ENTRY_ALIGNED void* RPMALLOC_CDECL realloc(void* ptr, size_t size) { return rprealloc(ptr, size); }
extern inline void* RPMALLOC_CDECL reallocf(void* ptr, size_t size) { return rpreallocf(ptr, size); }
extern inline void* RPMALLOC_CDECL aligned_alloc(size_t alignment, size_t size) { return rpaligned_alloc(alignment, size); }
extern inline void* RPMALLOC_CDECL memalign(size_t alignment, size_t size) { return rpmemalign(alignment, size); }
extern inline int RPMALLOC_CDECL posix_memalign(void** memptr, size_t alignment, size_t size) { return rpposix_memalign(memptr, alignment, size); }
extern inline ENTRY_ALIGNED void RPMALLOC_CDECL free(void* ptr) { rpfree(ptr); }
extern inline ENTRY_ALIGNED void RPMALLOC_CDECL cfree(void* ptr) { rpfree(ptr); }
extern inline size_t RPMALLOC_CDECL malloc_usable_size(void* ptr) { return rpmalloc_usable_size(ptr); }
extern inline size_t RPMALLOC_CDECL malloc_size(void* ptr) { return rpmalloc_usable_size(ptr); }
extern inline void* RPMALLOC_CDECL valloc(size_t size) { return rpvalloc(size); }
extern inline void* RPMALLOC_CDECL pvalloc(size_t size) { return rppvalloc(size); }
extern inline void* RPMALLOC_CDECL reallocarray(void* ptr, size_t count, size_t size) { return rpreallocarray(ptr, count, size); }
extern inline int RPMALLOC_CDECL reallocarr(void* ptr, size_t count, size_t size) { return rpreallocarr(ptr, count, size); }
extern inline size_t RPMALLOC_CDECL malloc_good_size(size_t size) { return rpmalloc_good_size(size); }
extern inline ENTRY_ALIGNED void RPMALLOC_CDECL vfree(void* ptr) { rpfree(ptr); }
#ifndef _WIN32
extern inline void* RPMALLOC_CDECL _aligned_malloc(size_t size, size_t alignment) { return rpaligned_alloc(alignment, size); }
#endif

#ifdef _WIN32
extern inline void* RPMALLOC_CDECL _malloc_base(size_t size) { return rpmalloc(size); }
extern inline void RPMALLOC_CDECL _free_base(void* ptr) { rpfree(ptr); }
extern inline void* RPMALLOC_CDECL _calloc_base(size_t count, size_t size) { return rpcalloc(count, size); }
extern inline size_t RPMALLOC_CDECL _msize(void* ptr) { return rpmalloc_usable_size(ptr); }
extern inline size_t RPMALLOC_CDECL _msize_base(void* ptr) { return rpmalloc_usable_size(ptr); }
extern inline void* RPMALLOC_CDECL _realloc_base(void* ptr, size_t size) { return rprealloc(ptr, size); }
#endif

#ifdef _WIN32
// For Windows, #include <rpnew.h> in one source file to get the C++ operator overrides implemented in your module
#else
// Overload the C++ operators using the mangled names (https://itanium-cxx-abi.github.io/cxx-abi/abi.html#mangling)
// operators delete and delete[]
#define RPDEFVIS __attribute__((visibility("default")))
extern void _ZdlPv(void* p); void RPDEFVIS ENTRY_ALIGNED _ZdlPv(void* p) { rpfree(p); }
extern void _ZdaPv(void* p); void RPDEFVIS ENTRY_ALIGNED _ZdaPv(void* p) { rpfree(p); }
extern void _ZdlPvRKSt9nothrow_t(void* p, rp_nothrow_t t); void RPDEFVIS ENTRY_ALIGNED _ZdlPvRKSt9nothrow_t(void* p, rp_nothrow_t t) { (void)sizeof(t); rpfree(p); }
extern void _ZdaPvRKSt9nothrow_t(void* p, rp_nothrow_t t); void RPDEFVIS ENTRY_ALIGNED _ZdaPvRKSt9nothrow_t(void* p, rp_nothrow_t t) { (void)sizeof(t); rpfree(p); }
extern void _ZdlPvSt11align_val_tRKSt9nothrow_t(void* p, size_t align, rp_nothrow_t t); void RPDEFVIS ENTRY_ALIGNED _ZdlPvSt11align_val_tRKSt9nothrow_t(void* p, size_t align, rp_nothrow_t t) { (void)sizeof(align); (void)sizeof(t); rpfree(p); }
extern void _ZdaPvSt11align_val_tRKSt9nothrow_t(void* p, size_t align, rp_nothrow_t t); void RPDEFVIS ENTRY_ALIGNED _ZdaPvSt11align_val_tRKSt9nothrow_t(void* p, size_t align, rp_nothrow_t t) { (void)sizeof(align); (void)sizeof(t); rpfree(p); }
// Operators new and new[], normal and aligned. size_t is unsigned long on every Apple target, mangled as m
extern void* _Znwm(size_t size); void* RPDEFVIS ENTRY_ALIGNED _Znwm(size_t size) { return rpmalloc(size); }
extern void* _Znam(size_t size); void* RPDEFVIS ENTRY_ALIGNED _Znam(size_t size) { return rpmalloc(size); }
extern void* _Znwmm(size_t size, size_t align); void* RPDEFVIS ENTRY_ALIGNED _Znwmm(size_t size, size_t align) { return rpaligned_alloc(align, size); }
extern void* _Znamm(size_t size, size_t align); void* RPDEFVIS ENTRY_ALIGNED _Znamm(size_t size, size_t align) { return rpaligned_alloc(align, size); }
extern void* _ZnwmSt11align_val_t(size_t size, size_t align); void* RPDEFVIS ENTRY_ALIGNED _ZnwmSt11align_val_t(size_t size, size_t align) { return rpaligned_alloc(align, size); }
extern void* _ZnamSt11align_val_t(size_t size, size_t align); void* RPDEFVIS ENTRY_ALIGNED _ZnamSt11align_val_t(size_t size, size_t align) { return rpaligned_alloc(align, size); }
extern void* _ZnwmRKSt9nothrow_t(size_t size, rp_nothrow_t t); void* RPDEFVIS ENTRY_ALIGNED _ZnwmRKSt9nothrow_t(size_t size, rp_nothrow_t t) { (void)sizeof(t); return rpmalloc(size); }
extern void* _ZnamRKSt9nothrow_t(size_t size, rp_nothrow_t t); void* RPDEFVIS ENTRY_ALIGNED _ZnamRKSt9nothrow_t(size_t size, rp_nothrow_t t) { (void)sizeof(t); return rpmalloc(size); }
extern void* _ZnwmSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t); void* RPDEFVIS ENTRY_ALIGNED _ZnwmSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t) { (void)sizeof(t); return rpaligned_alloc(align, size); }
extern void* _ZnamSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t); void* RPDEFVIS ENTRY_ALIGNED _ZnamSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t) { (void)sizeof(t); return rpaligned_alloc(align, size); }
// Operators sized delete and delete[], normal and aligned
extern void _ZdlPvm(void* p, size_t size); void RPDEFVIS ENTRY_ALIGNED _ZdlPvm(void* p, size_t size) { rpfree(p); (void)sizeof(size); }
extern void _ZdaPvm(void* p, size_t size); void RPDEFVIS ENTRY_ALIGNED _ZdaPvm(void* p, size_t size) { rpfree(p); (void)sizeof(size); }
extern void _ZdlPvSt11align_val_t(void* p, size_t align); void RPDEFVIS ENTRY_ALIGNED _ZdlPvSt11align_val_t(void* p, size_t align) { rpfree(p); (void)sizeof(align); }
extern void _ZdaPvSt11align_val_t(void* p, size_t align); void RPDEFVIS ENTRY_ALIGNED _ZdaPvSt11align_val_t(void* p, size_t align) { rpfree(p); (void)sizeof(align); }
extern void _ZdlPvmSt11align_val_t(void* p, size_t size, size_t align); void RPDEFVIS ENTRY_ALIGNED _ZdlPvmSt11align_val_t(void* p, size_t size, size_t align) { rpfree(p); (void)sizeof(size); (void)sizeof(align); }
extern void _ZdaPvmSt11align_val_t(void* p, size_t size, size_t align); void RPDEFVIS ENTRY_ALIGNED _ZdaPvmSt11align_val_t(void* p, size_t size, size_t align) { rpfree(p); (void)sizeof(size); (void)sizeof(align); }
#endif
#endif

#if USE_INTERPOSE

__attribute__((used)) static const interpose_t macinterpose_malloc[]
__attribute__ ((section("__DATA, __interpose"))) = {
	//new and new[]
	MAC_INTERPOSE_PAIR(rpmalloc, _Znwm),
	MAC_INTERPOSE_PAIR(rpmalloc, _Znam),
	MAC_INTERPOSE_PAIR(rpaligned_alloc_reverse, _Znwmm),
	MAC_INTERPOSE_PAIR(rpaligned_alloc_reverse, _Znamm),
	MAC_INTERPOSE_PAIR(rpmalloc_nothrow, _ZnwmRKSt9nothrow_t),
	MAC_INTERPOSE_PAIR(rpmalloc_nothrow, _ZnamRKSt9nothrow_t),
	MAC_INTERPOSE_PAIR(rpaligned_alloc_reverse, _ZnwmSt11align_val_t),
	MAC_INTERPOSE_PAIR(rpaligned_alloc_reverse, _ZnamSt11align_val_t),
	MAC_INTERPOSE_PAIR(rpaligned_alloc_reverse_nothrow, _ZnwmSt11align_val_tRKSt9nothrow_t),
	MAC_INTERPOSE_PAIR(rpaligned_alloc_reverse_nothrow, _ZnamSt11align_val_tRKSt9nothrow_t),
	//delete and delete[]
	MAC_INTERPOSE_PAIR(rpfree, _ZdlPv),
	MAC_INTERPOSE_PAIR(rpfree, _ZdaPv),
	MAC_INTERPOSE_PAIR(rpfree_size, _ZdlPvm),
	MAC_INTERPOSE_PAIR(rpfree_size, _ZdaPvm),
	MAC_INTERPOSE_PAIR(rpfree_aligned, _ZdlPvSt11align_val_t),
	MAC_INTERPOSE_PAIR(rpfree_aligned, _ZdaPvSt11align_val_t),
	MAC_INTERPOSE_PAIR(rpfree_size_aligned, _ZdlPvmSt11align_val_t),
	MAC_INTERPOSE_PAIR(rpfree_size_aligned, _ZdaPvmSt11align_val_t),
	//libc entry points
	MAC_INTERPOSE_PAIR(rpmalloc, malloc),
	MAC_INTERPOSE_PAIR(rpcalloc, calloc),
	MAC_INTERPOSE_PAIR(rprealloc, realloc),
	MAC_INTERPOSE_PAIR(rpreallocf, reallocf),
	MAC_INTERPOSE_PAIR(rpvalloc, valloc),
#if defined(__MAC_10_15) && __MAC_OS_X_VERSION_MIN_REQUIRED >= __MAC_10_15
	MAC_INTERPOSE_PAIR(rpaligned_alloc, aligned_alloc),
#endif
	MAC_INTERPOSE_PAIR(rpmemalign, memalign),
	MAC_INTERPOSE_PAIR(rpposix_memalign, posix_memalign),
	MAC_INTERPOSE_PAIR(rpfree, free),
	MAC_INTERPOSE_PAIR(rpfree, cfree),
	MAC_INTERPOSE_PAIR(rpmalloc_usable_size, malloc_usable_size),
	MAC_INTERPOSE_PAIR(rpmalloc_usable_size, malloc_size)
};

#endif

#if USE_ALIAS

#if defined(__GNUC__) && !defined(__clang__) && (__GNUC__ >= 9)
// Copy the target attributes (malloc, alloc_size) to the alias, GCC 9+ rejects aliases declared with
// less restrictive attributes than their target (-Wmissing-attributes)
#define RPALIAS(fn) __attribute__((alias(#fn), copy(fn), used, visibility("default")));
#else
#define RPALIAS(fn) __attribute__((alias(#fn), used, visibility("default")));
#endif

// Alias the C++ operators using the mangled names (https://itanium-cxx-abi.github.io/cxx-abi/abi.html#mangling)

// operators delete and delete[]
void _ZdlPv(void* p) RPALIAS(rpfree)
void _ZdaPv(void* p) RPALIAS(rpfree)

void _ZdlPvRKSt9nothrow_t(void* p, rp_nothrow_t t) RPALIAS(rpfree_nothrow)
void _ZdaPvRKSt9nothrow_t(void* p, rp_nothrow_t t) RPALIAS(rpfree_nothrow)
void _ZdlPvSt11align_val_tRKSt9nothrow_t(void* p, size_t a, rp_nothrow_t t) RPALIAS(rpfree_aligned_nothrow)
void _ZdaPvSt11align_val_tRKSt9nothrow_t(void* p, size_t a, rp_nothrow_t t) RPALIAS(rpfree_aligned_nothrow)

#if ARCH_64BIT
// 64-bit operators new and new[], normal and aligned
void* _Znwm(uint64_t size) RPALIAS(rpmalloc)
void* _Znam(uint64_t size) RPALIAS(rpmalloc)
void* _Znwmm(uint64_t size, uint64_t align) RPALIAS(rpaligned_alloc_reverse)
void* _Znamm(uint64_t size, uint64_t align) RPALIAS(rpaligned_alloc_reverse)
void* _ZnwmSt11align_val_t(size_t size, size_t align) RPALIAS(rpaligned_alloc_reverse)
void* _ZnamSt11align_val_t(size_t size, size_t align) RPALIAS(rpaligned_alloc_reverse)
void* _ZnwmRKSt9nothrow_t(size_t size, rp_nothrow_t t) RPALIAS(rpmalloc_nothrow)
void* _ZnamRKSt9nothrow_t(size_t size, rp_nothrow_t t) RPALIAS(rpmalloc_nothrow)
void* _ZnwmSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t) RPALIAS(rpaligned_alloc_reverse_nothrow)
void* _ZnamSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t) RPALIAS(rpaligned_alloc_reverse_nothrow)
// 64-bit operators delete and delete[], sized and aligned
void _ZdlPvm(void* p, size_t n) RPALIAS(rpfree_size)
void _ZdaPvm(void* p, size_t n) RPALIAS(rpfree_size)
void _ZdlPvSt11align_val_t(void* p, size_t a) RPALIAS(rpfree_aligned)
void _ZdaPvSt11align_val_t(void* p, size_t a) RPALIAS(rpfree_aligned)
void _ZdlPvmSt11align_val_t(void* p, size_t n, size_t a) RPALIAS(rpfree_size_aligned)
void _ZdaPvmSt11align_val_t(void* p, size_t n, size_t a) RPALIAS(rpfree_size_aligned)
#else
// 32-bit operators new and new[], normal and aligned
void* _Znwj(uint32_t size) RPALIAS(rpmalloc)
void* _Znaj(uint32_t size) RPALIAS(rpmalloc)
void* _Znwjj(uint32_t size, uint32_t align) RPALIAS(rpaligned_alloc_reverse)
void* _Znajj(uint32_t size, uint32_t align) RPALIAS(rpaligned_alloc_reverse)
void* _ZnwjSt11align_val_t(size_t size, size_t align) RPALIAS(rpaligned_alloc_reverse)
void* _ZnajSt11align_val_t(size_t size, size_t align) RPALIAS(rpaligned_alloc_reverse)
void* _ZnwjRKSt9nothrow_t(size_t size, rp_nothrow_t t) RPALIAS(rpmalloc_nothrow)
void* _ZnajRKSt9nothrow_t(size_t size, rp_nothrow_t t) RPALIAS(rpmalloc_nothrow)
void* _ZnwjSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t) RPALIAS(rpaligned_alloc_reverse_nothrow)
void* _ZnajSt11align_val_tRKSt9nothrow_t(size_t size, size_t align, rp_nothrow_t t) RPALIAS(rpaligned_alloc_reverse_nothrow)
// 32-bit operators delete and delete[], sized and aligned
void _ZdlPvj(void* p, size_t n) RPALIAS(rpfree_size)
void _ZdaPvj(void* p, size_t n) RPALIAS(rpfree_size)
void _ZdlPvSt11align_val_t(void* p, size_t a) RPALIAS(rpfree_aligned)
void _ZdaPvSt11align_val_t(void* p, size_t a) RPALIAS(rpfree_aligned)
void _ZdlPvjSt11align_val_t(void* p, size_t n, size_t a) RPALIAS(rpfree_size_aligned)
void _ZdaPvjSt11align_val_t(void* p, size_t n, size_t a) RPALIAS(rpfree_size_aligned)
#endif

void* malloc(size_t size) RPALIAS(rpmalloc)
void* calloc(size_t count, size_t size) RPALIAS(rpcalloc)
void* realloc(void* ptr, size_t size) RPALIAS(rprealloc)
void* reallocf(void* ptr, size_t size) RPALIAS(rpreallocf)
void* aligned_alloc(size_t alignment, size_t size) RPALIAS(rpaligned_alloc)
void* memalign(size_t alignment, size_t size) RPALIAS(rpmemalign)
int posix_memalign(void** memptr, size_t alignment, size_t size) RPALIAS(rpposix_memalign)
void free(void* ptr) RPALIAS(rpfree)
void cfree(void* ptr) RPALIAS(rpfree)
void* reallocarray(void* ptr, size_t count, size_t size) RPALIAS(rpreallocarray)
void* valloc(size_t size) RPALIAS(rpvalloc)
void* pvalloc(size_t size) RPALIAS(rppvalloc)
#if defined(__ANDROID__) || defined(__FreeBSD__)
size_t malloc_usable_size(const void* ptr) RPALIAS(rpmalloc_usable_size)
#else
size_t malloc_usable_size(void* ptr) RPALIAS(rpmalloc_usable_size)
#endif
size_t malloc_size(void* ptr) RPALIAS(rpmalloc_usable_size)
size_t malloc_good_size(size_t size) RPALIAS(rpmalloc_good_size)
void vfree(void* ptr) RPALIAS(rpfree)
void* _aligned_malloc(size_t size, size_t alignment) RPALIAS(rpaligned_alloc_reverse)
__attribute__((weak, visibility("default")))
int reallocarr(void* ptr, size_t count, size_t size);
int reallocarr(void* ptr, size_t count, size_t size) { return rpreallocarr(ptr, count, size); }

// end USE_ALIAS
#endif

#if defined(__GLIBC__) && defined(__linux__)

void* __libc_malloc(size_t size) RPALIAS(rpmalloc)
void* __libc_calloc(size_t count, size_t size) RPALIAS(rpcalloc)
void* __libc_realloc(void* p, size_t size) RPALIAS(rprealloc)
void __libc_free(void* p) RPALIAS(rpfree)
void __libc_cfree(void* p) RPALIAS(rpfree)

extern void* __libc_valloc(size_t size);
extern void* __libc_pvalloc(size_t size);

void*
__libc_valloc(size_t size) {
	return valloc(size);
}

void*
__libc_pvalloc(size_t size) {
	return pvalloc(size);
}
void* __libc_memalign(size_t align, size_t size) RPALIAS(rpmemalign)

int __posix_memalign(void** p, size_t align, size_t size) RPALIAS(rpposix_memalign)

#endif

// end ENABLE_OVERRIDE
#endif

#if ENABLE_DYNAMIC_LINK

#ifdef _WIN32

extern __declspec(dllexport) BOOL WINAPI
DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved);

extern __declspec(dllexport) BOOL WINAPI
DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved) {
	(void)sizeof(instance);
	if (reason == DLL_PROCESS_ATTACH) {
		rpmalloc_initialize(0);
	} else if (reason == DLL_PROCESS_DETACH) {
		// The C runtime can allocate later in the unload, and threads are already terminated if reserved is set
		global_module_detached = 1;
		if (!reserved)
			rpmalloc_finalize();
	} else if (reason == DLL_THREAD_ATTACH) {
		rpmalloc_thread_initialize();
	} else if (reason == DLL_THREAD_DETACH) {
		rpmalloc_thread_finalize();
	}
	return TRUE;
}

#endif

// end ENABLE_DYNAMIC_LINK
#endif

#if (defined(__GNUC__) || defined(__clang__))
#pragma GCC visibility pop
#endif

/* clang-format on */
