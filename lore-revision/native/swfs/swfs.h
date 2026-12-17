#ifndef SWFS_H_
#define SWFS_H_

#define SWFSDate    "2026-12-15"    
#define SWFSCopyright "Copyright (C) 1994-2026, Epic Game Tools, Inc."

#define SWFSVersion     "2026.12"
#define SWFSMajorVersion    2026
#define SWFSMinorVersion      12
#define SWFSReleaseNumber      3

#define SWFSCustomization      0
#define SWFSBuildNumber        0


//API for clients using the library

typedef unsigned char		swfs_ubyte;
typedef char				swfs_utf8;
typedef wchar_t				swfs_utf16;
typedef unsigned char		swfs_u8;
typedef unsigned short		swfs_u16;
typedef unsigned int		swfs_u32;
typedef unsigned long long	swfs_u64;
typedef void *				SWFSHandle;

#ifdef _MSC_VER
#define SWFS_API_FN				__declspec(dllexport)
#else
#define SWFS_API_FN				__attribute__((visibility("default")))
#endif

#ifdef __cplusplus
#define SWFS_API_START			extern "C" {
#define SWFS_API_END			}
#else //__cplusplus
#define SWFS_API_START
#define SWFS_API_END
#endif //__cplusplus

#define SWFS_MAX_PATH				32768
//the longest name of a file or directory: what Windows allows in one path component, 255 UTF-16 units.  Names are UTF-8 in
//this API, and a unit takes at most 3 bytes of it (a character outside the BMP is 2 units and 4 bytes), so a name is at most
//SWFS_MAX_FILENAME_LENGTH bytes; it has to satisfy both
#define SWFS_MAX_FILENAME_UTF16		255
#define SWFS_MAX_FILENAME_LENGTH	(SWFS_MAX_FILENAME_UTF16 * 3)

SWFS_API_START

#define SWFS_BUFF_ALIGN_LG2 16				//all direct file access buffers must be aligned to 64kb
#define SWFS_BUFF_ALIGN_BYTES(num_bytes)	((((size_t)(num_bytes)) + (1ULL << SWFS_BUFF_ALIGN_LG2) - 1ULL) & ~((1ULL << SWFS_BUFF_ALIGN_LG2) - 1ULL))
#define SWFS_READ_WHOLE_FILE				(~(size_t)0 & ~(size_t)((1ULL << SWFS_BUFF_ALIGN_LG2) - 1ULL))	//the largest aligned num_bytes: swfsReadFrozenFile() from 0 with it reads everything

//Error codes under SWFSResult_FirstError are HRESULTS
typedef enum {
	SWFSResult_Success,
	
	SWFSResult_FirstError		= 0x80000000,
	
	SWFSResult_FileNotFound,
	SWFSResult_BufferNotAligned,				//IO buffers must be aligned to 2^SWFS_BUFF_ALIGN_LG2 bytes (64kb)
	SWFSResult_BufferTooSmall,					//IO buffers must hold what the callback's first call asked for: the range read, rounded up to whole blocks
	SWFSResult_VirtualFileReadFailed,			//the read_file callback returned fewer bytes than the file's size says exist: the application's read fails
												//with an I/O error, and the next read of those bytes asks the client again.  Reported through the callback, not fatal
	SWFSResult_ThawPathConflict,				//a swfsThaw() entry, or the source's listing at the end of the thaw, would turn an existing file into a directory or a
												//directory into a file ("x\y" with x a file, say), and what is there has something of the user's (a change the client
												//has not seen, or a file or directory the user made or moved): the entry is skipped and the local node kept.  One that
												//is the source's own, unchanged here, is replaced and nothing is reported.  Also a list that names one thing as both a
												//file and a directory: the first entry wins
	SWFSResult_RangeNotAligned,					//swfsReadFrozenFile()'s offset and num_bytes must be multiples of 2^SWFS_BUFF_ALIGN_LG2 bytes (64kb)
	SWFSResult_DataCorruption,					//a data block's bytes do not match the hash recorded for them (SWFSInitFlag_BlockHashes).  Fatal, unless
												//SWFSInitFlag_TryBackupBlockOnDataCorruption is set: then it is reported through the callback and the read goes on
} SWFSResult_Enum;


#define NODE_MOD_FLAG_XM_LIST																	\
										NODE_MOD_FLAG_XM(NewNode					, 'N', 0)	\
										NODE_MOD_FLAG_XM(ChangeFlags				, 'F', 1)	\
										NODE_MOD_FLAG_XM(ChangeTree					, 'T', 2)	\
										NODE_MOD_FLAG_XM(Deleted					, 'D', 3)	\
										NODE_MOD_FLAG_XM(UpdateTimeCreate			, 'T', 4)	\
										NODE_MOD_FLAG_XM(UpdateTimeRead				, 'R', 5)	\
										NODE_MOD_FLAG_XM(UpdateTimeWrite			, 'W', 6)	\
										NODE_MOD_FLAG_XM(UpdateTimeChange			, 'G', 7)	\
										NODE_MOD_FLAG_XM(UpdateSize					, 'Z', 8)	\
										NODE_MOD_FLAG_XM(UpdateAttrs				, 'A', 9)	\
										NODE_MOD_FLAG_XM(UpdateName					, 'N', 10)	\
										NODE_MOD_FLAG_XM(DeVirtualize				, 'I', 11)	\
										NODE_MOD_FLAG_XM(Hydrate					, 'H', 12)	\
										NODE_MOD_FLAG_XM(BlockReserve				, 'V', 13)	\
										NODE_MOD_FLAG_XM(BlockAlloc					, 'M', 14)	\
										NODE_MOD_FLAG_XM(ChangedWhileFrozen			, 'F', 15)	\
										

#define NODE_MOD_FLAG_XM(name, flag_char, bit,  ...)	static const swfs_u32 SWFSNodeModFlag_##name = 1u << (bit);
NODE_MOD_FLAG_XM_LIST
#undef NODE_MOD_FLAG_XM

static const swfs_u32 SWFSNodeModFlag_DontFreeze = SWFSNodeModFlag_ChangedWhileFrozen;	//the same bit, reused for the client's answer in swfsFreeze()'s callback: the list never reports ChangedWhileFrozen itself

//swfsGetFrozenFileList() only: the file or directory changed since the freeze before this one was taken - written, by
//any means (a mapped view's writes included, which move no time and call no notify_write once the file is modified),
//resized, renamed, made, or its times or attributes set.  Without it, the entry's bytes, size and name are what that
//earlier freeze's entry for the path had, so what a client worked out from them then (a hash) still holds.  Set on
//everything the first freeze of a mount's first run lists; kept across a remount.  What changed while the earlier
//freeze was held counts as since it: that freeze's snapshot did not have it.  A change the earlier freeze did not hold
//(SWFSNodeModFlag_DontFreeze, or a file the freeze had no entry for) stays marked for the next freeze that does hold
//it: no list ever had those bytes.  No other list carries the bit.  swfsThaw() ignores it, so an entry of the frozen
//list can be handed to it as it is.  Not bit 19: that is SWFSThawFlag_SourceOnly, which a thaw reads in the same field
static const swfs_u32 SWFSNodeModFlag_ChangedSincePreviousFreeze = 1u << 20;

//swfsThaw() only: what an entry says the source holds at its path, in SWFSFile::mod_flags.  The lists swfs hands out
//never carry these bits, so an entry copied from one has none, and an entry with none is taken as it always was: where
//its path holds nothing and no reported deletion, it is made, as the file or directory its finfo describes - an empty
//file, for a finfo left zeroed.  The SWFSNodeModFlag_* bits of an entry are ignored
//
//SWFSThawFlag_NotInSource: the source holds nothing at the path, and finfo is ignored.  The entry commits a reported deletion of
//the path, exactly as an entry without the flag does.  A file that is there is named as an entry without the flag names
//it: it takes the source's state, which is to be gone, when its directory is reconciled.  A directory that is there is
//removed once the thaw's reconcile has left it empty, whoever made it - a directory the user made is removed by nothing
//else - and kept, with what is in it, while something the thaw does not remove remains: a file the user made that the
//list does not name, or one changed since the freeze (needs a source: SWFSCallbacks::fill_dir_begin).  Where there is
//nothing and no reported deletion, the entry is ignored and nothing is made: logged under SWFSLogFlag_Freeze, counted
//in SWFSThawResult::num_skipped_nothing_there
//
//SWFSThawFlag_InSource: the source holds the path, as finfo describes it.  Where the freeze reported the path deleted, the
//deletion is undone rather than committed (a reset, or a change of revision to one that holds what the user deleted): it
//leaves the modified list and the file or directory is made again from finfo - a directory empty, to be listed from the
//source when it is next opened.  The reported deletions of everything below the path go with it, and a deleted directory
//above it comes back with it, with the deletions below that one.  Nothing else has to be named for this: not the
//directory the path is in, not the root.  Named for the origin of a move the client has not committed, the file comes
//back at the origin and the moved file stays where it is, still read from that path.  Counted in
//SWFSThawResult::num_restored.  Anywhere else the entry is taken as one without the flag: it names what is there, or is
//made.
//
//Without either, an entry naming a reported deletion commits it, as SWFSThawFlag_NotInSource does, and what the source holds
//there comes back only when a thaw names the directory it is in.  With both, SWFSThawFlag_NotInSource is what counts
//
//SWFSThawFlag_WithOrigin: the entry names a file or directory the user moved or renamed, and the client committed the
//move whole: the deletion at its origin - the Deleted entry the freeze listed with this entry's file_index - is
//committed with it and need not be named.  Without the flag a move's origin is a deletion of its own: an entry naming
//only the moved file commits it at its new path, and the origin stays listed as deleted (file_index 0 from then on: no
//longer this file's) until an entry names it.  Does nothing where the entry names no moved file or directory, so it can
//be set on every entry; and nothing for a directory whose name the entry does not commit (see swfsThaw())
static const swfs_u32 SWFSThawFlag_NotInSource	= 1u << 16;
static const swfs_u32 SWFSThawFlag_InSource		= 1u << 17;
static const swfs_u32 SWFSThawFlag_WithOrigin		= 1u << 18;
//SWFSThawFlag_SourceOnly: the entry says one thing only - with this thaw the source at the path changes, or loses the
//path.  Nothing in the tree is touched for it: what is at the path keeps its state and its place on the modified list,
//nothing is made or removed, finfo and the other flags are ignored.  It is for a path the client changes in the source
//and has no other reason to name - where the user has made something of their own there, or moved away what was
//there - so that a file still read from the source at that path is given its bytes first (MOVED FILES AND THE THAW,
//at swfsThaw()).  Counted in SWFSThawResult::num_source_only
static const swfs_u32 SWFSThawFlag_SourceOnly		= 1u << 19;

//read_file, read_files only: in SWFSFile::mod_flags of the file a read is for.  The file is one the user moved or
//renamed, or is below a directory the user moved or renamed, and the move is not committed: path is where the source
//had it (SWFSFile::source_path of its entry in the modified list), not where it is.  The client answers such a read
//from the source as it last described it to swfs - by the mount's listings and the last thaw that returned true -
//and not from a state it is about to describe: one it holds ready for a thaw that has not returned yet.  For every
//other read the client answers from the newest state it has described or is describing (THE CLIENT'S PART, at
//swfsThaw()).  No other bit of mod_flags is set for a read.  Not bit 20: that is
//SWFSNodeModFlag_ChangedSincePreviousFreeze in the lists
static const swfs_u32 SWFSReadFlag_MovedSource		= 1u << 21;

#define SWFS_LOG_FLAG_XM_LIST							\
			SWFS_LOG_FLAG_XM(EventWrite,    0)			\
			SWFS_LOG_FLAG_XM(EventRead,     1)			\
			SWFS_LOG_FLAG_XM(ModifyNode,    2)			\
			SWFS_LOG_FLAG_XM(AllocNode,     3)			\
			SWFS_LOG_FLAG_XM(AllocMetadata, 4)			\
			SWFS_LOG_FLAG_XM(Freeze,        5)			\
			SWFS_LOG_FLAG_XM(AllocBlock,    6)			\
			SWFS_LOG_FLAG_XM(ReadBlock,     7)			\
			SWFS_LOG_FLAG_XM(WriteBlock,    8)			\
			SWFS_LOG_FLAG_XM(DriverOp,      9)			\
			SWFS_LOG_FLAG_XM(RawDriverBytes, 30)		\
			SWFS_LOG_FLAG_XM(ForceFileFlush, 31)


#define SWFS_LOG_FLAG_XM(name, val, ...)	static const swfs_u32 SWFSLogFlag_##name = 1 << (val);
SWFS_LOG_FLAG_XM_LIST
#undef SWFS_LOG_FLAG_XM

#define SWFS_SIMPLE_FILE_INFO

typedef struct {
	swfs_u64		time_create;
#	ifndef SWFS_SIMPLE_FILE_INFO
	swfs_u64		time_read;
	swfs_u64		time_change;
#	endif
	swfs_u64		time_write;

	swfs_u64		size;
	swfs_u64		attrs;
} SWFSFInfo;
//SOURCE FILE TIMES.  A client that keeps no times for its files gives 0 for time_write (and time_create) in
//swfsFillDirAddFiles() and swfsThaw(), and swfs gives the file one, so that a tool comparing times - an incremental
//build - sees a source file as newer than what was made from its earlier bytes:
// - a file a thaw names itself takes the time that thaw began.  The applications are held from before then, so
//   everything they wrote before the thaw is older
// - a file covered only by a directory the thaw names keeps the time it has, unless its size changed.  So a client
//   that changes a file's bytes names the file, not only a directory above it
// - a file or directory that first appears - in a listing, or made by a thaw - takes the time the last thaw began, or
//   the time the store was made before any: nothing in the source can have changed later than that
//The time is kept with the file from then on (across a remount too) and a later listing that says 0 does not move it.
//A time the client does give is the file's, as it always was.  For a file that is there already that is the time of
//its entry in fill_dir_begin's listing, which the thaw lists again: the finfo of a swfsThaw() entry is used only for
//what the thaw makes.  So a file of the user's that a thaw commits takes that thaw's time too, unless the listing gives
//it one, and what was built from it is built once more.  The create time, given as 0, is the one the file has, or the
//write time for a new one.
//Not covered: an application that read a file before a thaw and writes its output after it has an output newer than
//bytes it never saw.
//DIRECTORY TIMES.  A directory's write time moves when a name is added to it or removed from it, as on any file system:
//a tool that keeps a directory's listing for as long as its time is the one it saw (a build's cache of its scans) must
//see it move.  So a directory that has been listed, in which a thaw makes or removes a file or a directory - by an
//entry, or by the listing of a directory it names - takes the time that thaw began for its write time, whatever time
//the client gave it; its create time stays.  A thaw that only changes files that are there (their bytes, sizes, times)
//moves no directory, and neither does the first listing of a directory; one that was never listed keeps its time
//whatever a thaw makes in it, no application has seen its names.  The time is kept like a file's (across a remount too).
//A name an application makes, removes or renames through the mount moves the write time of the directory it is in to
//the time it is done (both directories of a move), as on any file system.  Needs a driver of 0.48.0.50 or later to
//show at once: with an older one the time shows when the directory above is next listed.  It is not a change the
//client is told of: a directory of the source is not on the modified list for its time.
//SWFSInit::source_dir_time, when given, is the earliest write and create time a directory of the source has: one that
//would be older - given an older time by the client, or dated before this was asked for - has that time instead, from
//the mount on.  For a client whose directories had times that never moved: with the time of its first mount by a
//library that moves them, kept and given at every mount since, every directory is newer than whatever was remembered
//of it before.  The same value has to be given at every mount: it is not kept in the store.

//ABI change: num_source_only and num_hydrated were added at the end of SWFSThawResult (40 -> 48 bytes), which
//swfsGetThawResult() writes whole: a client that calls it must be rebuilt against this header.
//ABI change: source_path was added at the end of SWFSFile, so sizeof(SWFSFile) grew by 8 bytes.  Clients must be rebuilt
//against this header.  swfs cannot tell which size a client was built with: an old client misreads every list (the
//entries are packed SWFSFiles), and swfs reads 8 bytes past each SWFSFile such a client hands in (swfsThaw(),
//swfsFillDirAddFiles()) as it copies them
typedef struct SWFSFile {
	swfs_utf8 *			path;
	SWFSFInfo			finfo;
	swfs_u32			file_index;
	swfs_u32			mod_flags;		//SWFSNodeModFlag_* OR'd; in an entry handed to swfsThaw(), SWFSThawFlag_* instead
	struct SWFSFile *	next;
	//where swfs reads the entry from in the source - the path read_file is asked for, fill_dir_begin for a directory -
	//when that is not path; NULL otherwise.  Set while a move is not committed (a freeze holds the moved file or directory
	//and the thaw that ends it names it), and survives a remount, for:
	//  a source file renamed or moved before it had bytes of its own, or below a renamed or moved source directory, as long
	//  as it still has none.  Once it is written its bytes are all its own and the source is never read for it: NULL
	//  an empty source file: NULL, there is nothing to read
	//  a source directory renamed or moved, or below one
	//A file or directory the user made has none: nothing of it is read from the source.
	//Set only by swfsGetModifiedFileList() and in the list swfsFreeze() hands its callback (the modified list at the
	//freeze), on the entries of files and directories that exist; a Deleted entry's is NULL (its path is a source path
	//already).  It points into the list's buffer, after path.  NULL in everything else swfs hands out: swfsGetFrozenFileList(),
	//the notify_* callbacks, read_file.  Ignored in what the client hands in (swfsThaw(), swfsFillDirAddFiles()).
	//Without it a renamed file's origin is only its Deleted entry with the same file_index, and that entry is not listed
	//once another file is at the origin.  A client that changes what the source holds at source_path changes what the
	//file reads
	swfs_utf8 *			source_path;
} SWFSFile;

inline bool swfsDidFileChange(swfs_u32 mod_flags) {
	//basically everything except UpdateTimeRead
	return (mod_flags & (
							SWFSNodeModFlag_NewNode						|
							SWFSNodeModFlag_ChangeFlags					|
							SWFSNodeModFlag_ChangeTree					|
							SWFSNodeModFlag_Deleted						|
							SWFSNodeModFlag_UpdateTimeCreate			|
							SWFSNodeModFlag_UpdateTimeWrite				|
							SWFSNodeModFlag_UpdateTimeChange			|
							SWFSNodeModFlag_UpdateSize					|
							SWFSNodeModFlag_UpdateAttrs					|
							SWFSNodeModFlag_UpdateName
						)
			) != 0;
}

//callbacks
typedef swfs_u64				(SWFSReadFileFn)			(SWFSHandle swfs_handle, struct SWFSFile *file, void *out_buffer, swfs_u64 read_offset, swfs_u64 num_bytes_to_read); //return number of bytes read.  Fewer than the file has from read_offset (by the size the client listed it with) is a failed read: SWFSResult_VirtualFileReadFailed
typedef void					(SWFSFillDirBeginFn)		(SWFSHandle swfs_handle, const swfs_utf8 *path);
typedef bool					(SWFSErrorCallbackFn)		(SWFSHandle swfs_handle, SWFSResult_Enum error_code, const char *src_filename, int src_line_num, const char *error_msg);

//Several reads in one call, each as read_file would be asked for it: the client sets num_bytes_read of every request.
//For a source that answers from somewhere slow (a server): it is given the reads together so that it can make them
//together, where read_file after read_file would have it wait for each in turn
typedef struct SWFSReadRequest {
	struct SWFSFile *	file;
	void *				out_buffer;
	swfs_u64			read_offset;
	swfs_u64			num_bytes_to_read;
	swfs_u64			num_bytes_read;		//out: as read_file returns it
} SWFSReadRequest;
typedef void					(SWFSReadFilesFn)			(SWFSHandle swfs_handle, SWFSReadRequest *requests, swfs_u32 num_requests);

//notify_write: the first write of a file or directory since the last thaw, and for a file every later change of its
//size or write time as the driver reports them - when a handle that wrote is closed or flushed, not at every write - so
//more than once for a file between two thaws.  swfs_file->finfo is the file as it is at the call.  Not called for a
//change of attributes alone, nor for writes through a mapped view once the file is modified - unless
//SWFSInit::mapped_write_notify_ms asks for those
typedef void					(SWFSNotifyWrite)			(SWFSHandle swfs_handle, SWFSFile *swfs_file);
typedef void					(SWFSNotifyCreateFileFn)	(SWFSHandle swfs_handle, SWFSFile *swfs_file);
typedef void					(SWFSNotifyMoveFn)			(SWFSHandle swfs_handle, SWFSFile *old_file, SWFSFile *new_file);
typedef void					(SWFSNotifyDeleteFn)		(SWFSHandle swfs_handle, SWFSFile *swfs_file);

typedef struct {
	SWFSReadFileFn *			read_file;
	SWFSFillDirBeginFn *		fill_dir_begin;
	SWFSErrorCallbackFn *		error_callback;

	SWFSNotifyWrite *			notify_write;
	SWFSNotifyCreateFileFn *	notify_create;
	SWFSNotifyMoveFn *			notify_move;
	SWFSNotifyDeleteFn *		notify_delete;
} SWFSCallbacks;

//optional (SWFSInit::storage): all of swfs's file writing, overridden, in one of two modes.
//
//SWFSStorageMode_Blocks - the store's own I/O.  Every read and write of the store (file data, the event log, block hashes) goes
//through storage.block instead of the swfs_datablock_* files in write_dir, the bytes exactly as swfs would have written
//them.  offset is a byte offset into the whole store: block index << 16, plus an offset inside the block for the event
//log's partial commits.  The store has no size: a write may land at any offset, and anything never written reads as
//zeros (a sparse file, or a blob store that returns zeros for what it does not hold, does both).  A new store is one
//nothing was ever written to.
//  read		num_bytes at offset into buff, all of them: zeros for whatever was never written
//  write		num_bytes from buff at offset
//  flush		everything written so far made durable
//
//SWFSStorageMode_Files - one ordinary file per volume file, through storage.file.  The I/O is block mode's, addressed by
//file instead of by store offset: everything swfs keeps about the volume - the tree, names, sizes, which blocks of a file
//hold data - is in the event log, and a file's data is at root_path\<n>, n its node index in decimal, block i of it at byte
//offset i << 16.  swfs writes whole 64 KiB blocks, so a file in root_path is at least its volume file's size rounded up to
//a block, and a truncate does not shorten it: the bytes past the new size are what a crash may still need, as block mode
//keeps a freed block until the event that frees it is durable.  The file is removed once its node is freed and that is
//durable.  Directories have no file and no directory is made: root_path has to exist.  path is root_path, the platform's
//separator and the number.
//The event log is a byte stream of its own, never a file.  After a crash root_path may hold files no node has any more
//(the free was durable, the removal not).  They are harmless: swfs only reads the blocks the log says it wrote, and a node
//that gets the number again writes over them.
//  read		num_bytes at offset into buff, all of them; zeros past the end of the file, or with no file
//  write		num_bytes from buff at offset; creates the file if it does not exist, a write past its end extends it
//  flush		the file's data made durable; true if there is no file
//  remove		the file; true if there is none
//  write_event	num_bytes appended to the event log, durable when it returns
//  read_events	at swfsInit(): the event log back, in order - exactly the bytes write_event was given, keeping them is the
//				client's responsibility.  Each call sets *out_bytes and *out_num_bytes to the bytes of one or more whole
//				write_event calls (all of them at once is fine: a file mapped or read whole), in the client's memory until
//				the next call; *out_num_bytes 0 at the end.  A write_event a crash cut short may be handed back as it is
//
//Either mode: called from swfs's io threads (SWFSInit::num_write_threads), synchronously, so they have to be thread-safe.
#define SWFS_STORAGE_RETRY_FOREVER	0xFFFFFFFFu

typedef enum {
	SWFSStorageMode_Blocks,
	SWFSStorageMode_Files,
} SWFSStorageMode_Enum;

typedef struct {
	SWFSStorageMode_Enum		mode;		//which of block and file below is set
	void *						user_data;
	union {
		struct {
			bool	(*read)		(SWFSHandle swfs_handle, void *user_data, swfs_u64 offset, void *buff, swfs_u32 num_bytes);
			bool	(*write)	(SWFSHandle swfs_handle, void *user_data, swfs_u64 offset, const void *buff, swfs_u32 num_bytes);
			bool	(*flush)	(SWFSHandle swfs_handle, void *user_data);
		} block;
		struct {
			const swfs_utf8 *	root_path;
			bool	(*read)			(SWFSHandle swfs_handle, void *user_data, const swfs_utf8 *path, swfs_u64 offset, void *buff, swfs_u32 num_bytes);
			bool	(*write)		(SWFSHandle swfs_handle, void *user_data, const swfs_utf8 *path, swfs_u64 offset, const void *buff, swfs_u32 num_bytes);
			bool	(*flush)		(SWFSHandle swfs_handle, void *user_data, const swfs_utf8 *path);
			bool	(*remove)		(SWFSHandle swfs_handle, void *user_data, const swfs_utf8 *path);
			bool	(*write_event)	(SWFSHandle swfs_handle, void *user_data, const void *bytes, swfs_u32 num_bytes);
			bool	(*read_events)	(SWFSHandle swfs_handle, void *user_data, const void **out_bytes, swfs_u32 *out_num_bytes);
		} file;
	};
} SWFSStorage;

static const swfs_u32 SWFSInitFlag_IncludeInspection				= 1;
static const swfs_u32 SWFSInitFlag_DontRunDriver					= 2;	//used for tools that don't want to mount a drive but want it loaded
static const swfs_u32 SWFSInitFlag_ReadOnly							= 4;	//drive is mounted but no writes can happen.  No backing store is created
static const swfs_u32 SWFSInitFlag_TryBackupBlockOnDataCorruption	= 8;	//a write was corrupted.  BACKUP swfs_datablock_* files before using this
static const swfs_u32 SWFSInitFlag_BlockHashes						= 16;	//keep an XXH3-64 hash of every data block and check it on every read (src/state/block_hashes.inl).
																			//Honoured only when the store is CREATED: a store has hashes for its whole life or never does.  Set
																			//on an existing store without them, or left off for one that has them, it logs a warning and the
																			//store's own setting is used
//HANDING A MOUNT OVER (below): take over the drive a process left parked at mount_path with swfsCloseForHandoff(),
//in place of mounting a new one.  Where the driver has no parked drive at mount_path the store is mounted as without
//the flag; swfsWasAdopted() says which it was
static const swfs_u32 SWFSInitFlag_Adopt							= 128;

//How much of a state table's address space is committed at a time, as lg2 of bytes: SWFS_MIN_COMMIT_LG2 (16, 64 KiB) to
//SWFS_MAX_COMMIT_LG2 (30, 1 GiB), or 0 for the default given beside each.  Every table reserves its whole range at
//swfsInit() and commits its first step then, so a large step is commit charge from the start; a small one is more
//commits as the table grows.  The memory is only resident once touched either way
#define SWFS_MIN_COMMIT_LG2		16
#define SWFS_MAX_COMMIT_LG2		30
typedef struct {
	swfs_u32					nodes;					//20  the node table
	swfs_u32					node_metadata;			//20  names and file info
	swfs_u32					block_idx_tbl;			//20  every file's block indices
	swfs_u32					block_idx_tbl_free;		//16  the block index table's free list
	swfs_u32					free_blocks;			//20  the free block stack
	swfs_u32					backing_file_handles;	//16  a handle per data file
	swfs_u32					block_hashes;			//16  SWFSInitFlag_BlockHashes: the hashes, their blocks' states, replay's bitmap
	swfs_u32					mod_list;				//16  the modified-node list and its positions
	swfs_u32					mod_list_deletions;		//16  the deletions kept for the next thaw
	swfs_u32					name_index;				//16  the directory name index
	swfs_u32					frozen_nodes;			//22  a freeze's node table, list and copy buffers
	swfs_u32					thaw;					//22  a thaw's lists
	swfs_u32					reconcile;				//20  a thaw's source reconcile
	swfs_u32					tombstones;				//16  what went from the source while frozen (entries and names)
	swfs_u32					moved_dirs;				//16  directories moved while frozen
	swfs_u32					deferred_frees;			//16  nodes whose freeing waits for the thaw
	swfs_u32					source_aliases;			//16  renamed source files' source paths (entries and paths)
	swfs_u32					scratch;				//20  the work thread's and the client's scratch stacks
} SWFSCommitLg2;

typedef struct {
	const swfs_utf8 *			name;
	const swfs_utf8 *			write_dir;
	const swfs_utf8 *			mount_path;
	swfs_u32					flags;
	swfs_u32					log_flags;

	const swfs_utf8 *			shared_memory_name;		//optional.  Set if you want to share memory for external tools (at most 200 bytes)

	//data writes go through a pool of this many threads; anything below 1 is taken as 1 (synchronous).  While
	//num_callback_threads is 0 the same pool also runs the callbacks swfs makes off its work thread (read_file and
	//fill_dir_begin), and with 1 here it makes none off it
	int							num_write_threads;
	SWFSCallbacks				callbacks;


	//optional: the log file, "conLog.txt" in the working directory when NULL.  Logging and error_callback belong to the
	//process: the first swfsInit() opens the log, the last swfsClose() closes it, and in between the most recent
	//swfsInit()'s error_callback, log_flags and (if it was the first) log_path are in force.  swfsInit()/swfsClose()
	//can be called any number of times in a process
	const char *				log_path;

	//optional: the driver's data cache for this mount, in MiB.  0 leaves the size to SWFS. The cache is 1/8 of the machine's 
	//spare physical memory, between 64 MiB and 32 GiB (and at most 1/4 of the physical memory), looked at again every few seconds.
	// It shrinks when memory becomes short and grows when there is room, each time by emptying the cache.
	//nonpaged memory, mapped into this process too: the driver allocates it at the first read or write and gives it back
	//after 60 s without one, rounded up to whole 16 MiB slabs.  swfsInit() fails (a fatal error) when this is more than
	//half of the machine's physical memory or more than 65536 (64 GiB, the driver's 4096 slabs).  When the allocation
	//still fails (memory in use elsewhere), that read or write fails with STATUS_INSUFFICIENT_RESOURCES.
	swfs_u32					driver_cache_mb;

	//optional: the state tables' commit steps (SWFSCommitLg2 above); any left 0 take their defaults
	SWFSCommitLg2				commit_lg2;

	//optional: swfs's file writing, overridden (SWFSStorage above); NULL keeps the swfs_datablock_* files in write_dir.
	//Copied at swfsInit(); every function of the mode's struct is required
	SWFSStorage *				storage;
	//optional: how long a failing storage call is retried before it is a fatal error, in ms; 0 takes 10000,
	//SWFS_STORAGE_RETRY_FOREVER never gives up
	swfs_u32					storage_retry_ms;

	//optional: threads of their own for the callbacks swfs makes off its work thread - read_file for a driver READ and
	//for files fetched ahead, fill_dir_begin for a directory's listing - so that a slow source keeps neither the data
	//writes nor the work thread waiting: up to this many callbacks are in the client at once, and a directory the
	//driver asks about is listed on one of them while the work thread goes on with other requests.  0: the callbacks
	//share the write pool (num_write_threads), as before.  At most 64.  The callbacks have to be thread-safe either way
	int							num_callback_threads;

	//optional: read_file for several files at once (SWFSReadRequest above).  swfs uses it where it reads files nobody has
	//asked for yet - a directory's small files, fetched ahead of their first read - and falls back to read_file, a file
	//at a time, when it is NULL.  Called from the same threads as read_file, several calls at once.  (Here and not in
	//SWFSCallbacks so that no field before it moves)
	SWFSReadFilesFn *			read_files;

	//optional, all off at 0: what swfs asks of the client before the driver asks swfs for it, for a source that is slow
	//to answer (a server).  The callbacks they make are made off the work thread (num_callback_threads,
	//num_write_threads), several at once
	//dir_readahead 1: when a directory is listed, the listings of its subdirectories are asked for (fill_dir_begin)
	//  ahead of the first open of each
	//dir_push_depth, with dir_readahead: a listing fetched ahead is handed to the driver at once and its own
	//  subdirectories are fetched in turn, this many levels below the last directory the driver asked for
	//prefetch_mode: the small files of a directory are read (read_file, read_files) ahead of their first read.
	//  1: when the first file of the directory is read.  2: and when the directory is listed
	//prefetch_max_jobs: how many directories' files are being fetched at once; 0 takes 16, at most 64
	//prefetch_open_threads, with prefetch_mode: this many threads (at most 8) open each fetched file once on the mount,
	//  so that the application's first open of it is not the file's first
	//prefetch_spread 1, with prefetch_mode 1: a first read in a second directory of the same parent fetches the small
	//  files of every listed directory below that parent
	int							dir_readahead;
	int							dir_push_depth;
	int							prefetch_mode;
	int							prefetch_max_jobs;
	int							prefetch_open_threads;
	int							prefetch_spread;

	//optional, Windows: 1 mounts the drive as a Dev Drive - a developer volume that is trusted, as `fsutil devdrv query`
	//shows it.  Which file system filters Windows then attaches, and how Defender scans, is Windows' Dev Drive policy
	//on that machine; the lists of filters allowed per volume (fsutil devdrv setfiltersallowed /volume) are not
	//supported.  The process that mounts decides this, without an administrator; 0 (the default) mounts an ordinary
	//volume.  Needs a driver of 0.48.0.21 or later: an older one mounts an ordinary volume
	int							dev_drive;
	//optional, DIRECTORY TIMES (above): no directory of the source is older than this, 0 for no such time.
	//ABI change: added after dev_drive in SWFSInit, which swfsInit() reads whole: a client must be rebuilt against this header
	swfs_u64					source_dir_time;

	//optional, Windows: how much the driver keeps of this mount's directory listings, in MiB.  0 leaves it at the 1024
	//the driver always had, which is about a million files and directories: a tree with more is listed again by
	//swfs, a part at a time, every time something walks it.  256 to 65536; non-paged memory, taken as directories
	//are listed and given back as they go unused - not reserved.  The driver keeps 1024 files and directories that
	//nobody has open for each MiB (at most 12 million).  Needs a driver that has
	//epicvfs_attach_params::listing_cache_mb: an older one keeps what it always kept
	swfs_u32					driver_listing_cache_mb;

	//optional, Windows: how long the driver keeps the listing of a directory nobody has open after it was last used,
	//in seconds.  0 leaves it at the 300 the driver always had; 5 to 86400.  With more, a tree that was walked is
	//still in the driver when it is walked again later (within driver_listing_cache_mb), and swfs is not asked for
	//it again.  Needs a driver that has epicvfs_attach_params::listing_idle_seconds
	swfs_u32					driver_listing_idle_seconds;

	//optional, Windows: how long the driver keeps its cache of file data once nothing reads or writes the mount, in
	//minutes.  0 leaves it at the minute the driver always had: the whole cache is then freed, and a program that
	//starts again later reads everything from the host again.  1 to 254; 255 keeps it for as long as the mount
	//stands.  The memory is the driver's, non-paged, up to driver_cache_mb (or what swfs sizes it to when that is 0,
	//which shrinks when the machine's memory runs short).  Needs a driver that has
	//epicvfs_attach_params::buffer_idle_minutes
	swfs_u32					driver_cache_idle_minutes;

	//optional, Windows: how much the driver keeps of files that fit in one block (64 KiB), whole, in GiB.  0 leaves it
	//at the 2 the driver always had; 1 to 255.  Paged memory of the driver's, taken as files are read.  A tree with
	//more than this in small files is read from the host again every time a program goes through it, a directory at
	//a time (the files fetched ahead are these).  Needs a driver that has epicvfs_attach_params::small_cache_gb
	swfs_u32					driver_small_cache_gb;

	//optional, Windows: nonzero gives the volume a change journal (what NTFS calls the USN journal), so that an
	//application can ask what changed on the drive since it last looked instead of walking it: FSCTL_QUERY_USN_JOURNAL,
	//FSCTL_READ_USN_JOURNAL and FSCTL_READ_UNPRIVILEGED_USN_JOURNAL on a handle of the volume.  A record names a file or
	//directory and the directory it is in by the ids a listing gives (FILE_ID_128, the id in the low 8 bytes), and has
	//no name.  One is written for every name made, removed, renamed or changed through the mount, and for every
	//directory a swfsThaw() or swfsInvalidate() has the driver list again - a change the source makes that swfs is not
	//told of is in no record. Once enabled on a writable store, journal history, cursors and file generations
	//replay with the event log. The last 1,048,576 records are readable. A later zero hides the journal while
	//changes continue to be recorded. Older libraries cannot read stores containing these journal events.
	//Metadata can be acknowledged before the deferred event log commit (normally 10 ms).
	//A process crash can discard the uncommitted tail, including its journal entries.
	//Reading the journal commits the log through the returned cursor before replying.
	//Requires a driver with epicvfs_attach_params::journal.
	swfs_u32					change_journal;

	//optional, Windows: nonzero gives files and directories alternate data streams, as NTFS has them ("name:stream",
	//the volume reports FILE_NAMED_STREAMS).  A stream is kept as a file of its own beside the one it belongs to, named
	//"name:stream": no listing of the mount shows it, and it is removed and renamed with its file.  THE APPLICATION
	//SEES IT AS A FILE: its path is in the modified and deleted lists, swfsFileInfo() and the read callback are asked
	//for it, and a thaw that names it gives it a source like any file - so leave this zero unless paths with a ':' in
	//their last name are something the application handles.  A store keeps the streams it has when a later mount
	//leaves this zero: they are then files the mount lists under those names and does not open.  Needs a driver that knows
	//EPICVFS_FEATURE_STREAMS; an older one refuses a name with a ':' as it always did.
	swfs_u32					named_streams;

	//optional, Windows: nonzero gives files hard links (CreateHardLink(), the volume reports FILE_SUPPORTS_HARD_LINKS).
	//Through the mount the names of a file are one file: what is written through one is read through the others, and
	//the file is there until its last name is removed.  IN THE STORE AND TO THE APPLICATION EACH NAME IS A FILE OF ITS
	//OWN with the same bytes - swfs writes what is written to the file to every name of it - so the modified list, a
	//freeze and a thaw have a file for each name, and a file with two names takes its room twice.  A name that a thaw
	//gives a source is from then on a file by itself.  Up to 16 names for a file.  A store keeps its links when a later
	//mount leaves this zero: the names are then separate files, and one that is written stops being a name of the
	//other.  Needs a driver that knows EPICVFS_FEATURE_LINKS; an older one refuses to make a link as it always did.
	swfs_u32					hard_links;

	//optional, Windows: nonzero gives the volume symbolic links and junctions (CreateSymbolicLink(), mklink, mklink /J;
	//the volume reports FILE_SUPPORTS_REPARSE_POINTS).  An open that goes through a link goes where the link points,
	//on this volume or another, as on NTFS.  TO THE APPLICATION A LINK IS TWO THINGS: the file or directory "name",
	//empty, with FILE_ATTRIBUTE_REPARSE_POINT (0x400) in its attributes, and beside it a file "name::$REPARSE" whose
	//content is where the link points, as Windows keeps it (a REPARSE_DATA_BUFFER, see FSCTL_GET_REPARSE_POINT).  Both
	//are in the modified and deleted lists, swfsFileInfo() and the read callback are asked for them, and a thaw
	//that names both - the attribute on the one, the content of the other - makes a link.  No listing of the mount
	//shows the second file and no application opens it.  So leave this zero unless such paths are something the
	//application handles.  Only those two kinds of link: any other reparse tag is refused.  Making a symbolic link
	//takes the privilege it takes on NTFS (an administrator, or developer mode).  A store keeps its links when a later
	//mount leaves this zero: a link is then an empty file or directory, with "name::$REPARSE" listed beside it.
	//Needs a driver that knows EPICVFS_FEATURE_REPARSE; an older one refuses to make a link as it always did.
	swfs_u32					symbolic_links;

	//optional, Windows: nonzero has notify_write called for a file that is written through a mapped view
	//(MapViewOfFile()), once every this many milliseconds at most for one file, and once more after the last of what
	//was written has come to swfs.  0: as it always was - notify_write is called for the first write of the file since
	//the last thaw and not for the ones through the view that follow, and they do not move the file's write time.
	//Windows writes a view's pages to the volume when it chooses to, about once a second, and the driver looks once a
	//second: a value below 1000 is 1000, and the call comes a second or two after the write.  With it the file's write
	//time moves when its pages are written.  Needs a driver that has epicvfs_attach_params::mapped_write_notify_ms
	//(0.49.1.0); with an older one nothing changes, and swfs logs that
	swfs_u32					mapped_write_notify_ms;
} SWFSInit;

//What the last swfsThaw() made of its list (swfsGetThawResult()).  Every entry is counted once: taken, or skipped.  A
//skipped entry is also logged with its path and the reason, in every log; the Freeze log flag logs the taken ones too
typedef struct {
	swfs_u32					num_entries;						//the entries in the list
	//taken
	swfs_u32					num_existing;						//named a file or directory that exists
	swfs_u32					num_created;						//named nothing that exists: made
	swfs_u32					num_deletions_committed;			//named a deletion the freeze reported
	//skipped
	swfs_u32					num_skipped_unreported_deletion;	//named a deletion the freeze did not report: the origin of a move whose file was left
																	//out of the freeze (SWFSNodeModFlag_DontFreeze), or a deletion made since the freeze
	swfs_u32					num_skipped_path;					//the path does not fit once mapped to the local tree, a name in it is longer than
																	//SWFS_MAX_FILENAME_UTF16, or it ends inside a UTF-8 sequence
	swfs_u32					num_skipped_conflict;				//SWFSResult_ThawPathConflict was reported for it
	swfs_u32					num_skipped_changed_while_frozen;	//its name, or a directory on its way, was removed or renamed away while frozen
	swfs_u32					num_skipped_nothing_there;			//SWFSThawFlag_NotInSource, of a path that holds nothing and has no reported deletion
	//taken
	swfs_u32					num_restored;						//SWFSThawFlag_InSource, of a path the freeze reported deleted: the deletion undone, the path made again
	//skipped: nothing in the tree was to be done for it
	swfs_u32					num_source_only;					//SWFSThawFlag_SourceOnly
	//not entries: the moved files given bytes of their own before the thaw, because an entry names the path they were
	//read from (MOVED FILES AND THE THAW, at swfsThaw())
	swfs_u32					num_hydrated;
} SWFSThawResult;

//To use: call 2x. Once with start_buff == NULL to ask for a buffer of num_bytes, and once with
//start_buff set to fill with data.  Set *out_num_buff_bytes to how many bytes were actually allocated 
//and NULL on the second call
typedef swfs_ubyte *SWFSDataCBFn(SWFSHandle swfs_handle, void *user_data, swfs_ubyte *start_buff, size_t num_bytes, size_t *out_num_buff_bytes);

//API Functions
//*out_swfs_handle is the mount's handle.  NULL, with the reason as the last error (Windows), where the machine and not
//the caller is why there is no mount:
//  ERROR_NO_SYSTEM_RESOURCES       the driver has no volume, or no memory, left for another mount.  The same call
//                                  succeeds once the driver has room
//  ERROR_SERVICE_DOES_NOT_EXIST    the EpicVFS driver is not installed (SetupEpicVFS.exe installs it)
//  ERROR_ACCESS_DENIED             the driver is installed and not loaded, and this process is not allowed to start it
//                                  (an elevated process is, or 'sc start epicvfs')
//  anything else                   the driver is installed and did not start: the service manager's error for it
//Nothing is mounted and the store is closed again; the mounts the process already has go on.  The log says which it
//was.  Every other failure is a fatal error (error_callback).
SWFS_API_FN	void		swfsInit				(SWFSInit *init, SWFSHandle *out_swfs_handle);
//Writes the driver's cached data back into the store first (clients need not FlushFileBuffers() before an unmount);
//a client still writing through the mount is given 10 s, then what it has not finished is lost
SWFS_API_FN	void		swfsClose				(SWFSHandle swfs_handle);
//HANDING A MOUNT OVER.  One process closes a store and another (a newer build of the same client) opens it,
//and the drive stays mounted in between: files stay open, what the driver has listed and cached it goes on answering,
//and whatever else applications ask waits in the driver for the second process (EPICVFS_FSCTL_PARK, epicvfs.h).
//  first process:   swfsCloseForHandoff(handle)                 true: the drive is parked and the store is closed
//  second process:  swfsInit() with SWFSInitFlag_Adopt, the same mount_path, write_dir and storage
//swfsCloseForHandoff() is swfsClose() in everything else: the driver's cache is written back and the store closed, and
//the handle is invalid after it.  false: the drive was not parked - a freeze or thaw is under way, the driver is one
//without the code, or it still had work with this process after 10 s - and it has been unmounted, as swfsClose() does.
//The driver gives the second process EPICVFS_PARK_TIMEOUT_MS (two minutes) to adopt the drive, then unmounts it.
//The second process must run as the same user as the first, elevated if the first was, and open the store read-only
//if the first did: the driver hands a parked drive to no other.  Its swfsInit() may be called as soon as the first
//has called swfsCloseForHandoff(): it waits up to a minute for the drive to be left before it opens the store, which
//the first process writes to until then. A busy timeout returns a null handle and ERROR_BUSY.
//A first process that dies before swfsCloseForHandoff() returns leaves no
//drive: it is unmounted, as by any crash.
//The cache size, the drive's name and SWFSInit::source_dir_time are the first process's for as long as the drive
//lives; the second's are not applied to what the driver already holds.
//The client's side of the bargain: the second process must open THE SAME STORE and serve the same source - every node
//the driver holds is named by the index it has in the store's log, and the log replayed gives each the same index.
SWFS_API_FN bool		swfsCloseForHandoff		(SWFSHandle swfs_handle);
//true if this handle's swfsInit() took over a parked drive (SWFSInitFlag_Adopt)
SWFS_API_FN bool		swfsWasAdopted			(SWFSHandle swfs_handle);
SWFS_API_FN bool		swfsIsBusy				(SWFSHandle swfs_handle);
//swfsFreeze() and swfsThaw() queue the work and the work thread does it: wait_ms says whether the call waits for that.
//  wait_ms < 0   no wait: true means queued, swfsIsFrozen() turns once the work is done
//  wait_ms == 0  wait until it is done, however long
//  wait_ms > 0   wait at most that many milliseconds for the work to be taken; what is not taken by then is withdrawn.
//                A thaw that has already begun cannot be withdrawn: it is waited for past the time, to its end
//false: the freeze or thaw does NOT happen, whatever the reason - refused (already frozen or a freeze queued, the driver's
//writes not getting through, no driver attached, the store closing, a wait asked for on swfs's own work thread from a
//callback, which would deadlock), or withdrawn when the wait ended.  A freeze's list given to cb_fn means nothing then.
//true with a wait: done - the freeze taken, or the thaw over and the driver caught up with it (swfsIsFrozen() false).
//true without a wait: queued; swfsIsFrozen() turns once the work is done (a store closed before then drops it)
//A freeze's snapshot is what applications had completed at the call: they are held from the call until it is taken
SWFS_API_FN	bool		swfsFreeze				(SWFSHandle swfs_handle, SWFSDataCBFn *cb_fn, void *cb_user_data, int wait_ms);		//cb_fn is called once with a linked list of SWFSFile *.  Set mod_flags bit SWFSNodeModFlag_DontFreeze for each file you don't want included in a freeze. SWFS owns the data, do not free it
//files: a linked list of what the client committed to the source, by path, in the source's terms (a directory has
//A named file takes the source's state and comes off the modified list.  A named directory is relisted against the
//source: its unmodified files are refreshed, names the source added or removed come and go - but nothing below it is
//committed: a modified file in it, held by the freeze or not, stays modified until a thaw names the file itself.  A name the user
//touched while frozen keeps the swfs version.  NULL names nothing: the freeze ends and the list is as it was.
//An entry naming a deletion the freeze reported commits it: the deletion leaves the modified list, and with a deleted
//directory's go the reported deletions of everything that was below it.
//Spelling: where an entry spells a name in another case than the tree has it, the entry is the client's word on how the
//source spells it, and the file or directory takes that spelling - as a directory takes the spelling of the source's
//listing when the directory it is in is relisted.  Except a directory the user renamed, until a thaw commits that
//rename: an entry commits a directory's name by spelling it as the freeze reported it.  One that spells it in another
//case names it as the source still has it: the directory is relisted, but its rename stays the user's and stays on the
//modified list, and neither that entry, nor a path through the directory, nor the source's listing respells it.
//A path is matched whatever its delimiters: '\' or '/', with or without a leading one, repeated or trailing ones
//("dir/file.txt" is "\dir\file.txt"), and its names without regard to case.  An entry's mod_flags may carry
//SWFSThawFlag_* (above); swfsGetThawResult() says what became of the entries
//An entry's source_path is ignored.
//MOVED FILES AND THE THAW.  A source file the user moved or renamed before it had bytes of its own is still read from
//the source at the path it had (SWFSFile::source_path), and so is a file below a directory the user moved.  A thaw
//whose entry names that path - any entry: one that commits a new file made there, a deletion, SWFSThawFlag_InSource,
//or SWFSThawFlag_SourceOnly where the client has nothing else to say of the path - says the source there is no longer
//the moved file's.  So before the thaw is queued, with the applications already held, each such file is read whole
//through read_file (SWFSReadFlag_MovedSource: answered from the source as it was last described, which the client
//therefore keeps until swfsThaw() has returned) and keeps the bytes as its own, as its first write would have.
//THE CLIENT'S PART: the client answers read_file, read_files and fill_dir_begin from the state the thaw describes
//from before it calls swfsThaw(), not once the call has returned: the thaw is applied on swfs's work thread, and a
//file it refreshed can be read, on another thread than the caller's, before the call returns.  Only a read with
//SWFSReadFlag_MovedSource is answered from the source as the client described it before - the copies above are such
//reads, made before the thaw is taken - and the client keeps that state for them until swfsThaw() has returned.  If
//swfsThaw() returns false the thaw did not happen, and the client goes back to answering from the state it had.
//Its source_path is NULL from then on.  Not a file whose move this thaw commits (an entry names the file, or the moved
//directory it is below, where it is now) and not one that is named itself: those take the source's state.  A
//directory entry stands for no file in it here: a file's own source path has to be named.
//The copies are made on swfs's work thread and are waited for whatever wait_ms is, outside its time.  If one cannot
//be read (SWFSResult_VirtualFileReadFailed), swfsThaw() returns false and the thaw does not happen: that file is as it
//was, the ones copied before it stay copied, and the client goes on answering from the state it last described.
//Called on swfs's work thread (from a callback) while a moved file is still read from the source, swfsThaw() returns
//false: the copies cannot be waited for there.  swfsGetThawResult() counts the files copied (num_hydrated)
SWFS_API_FN	bool		swfsThaw				(SWFSHandle swfs_handle, const SWFSFile *files, int wait_ms);	//wait_ms: as swfsFreeze()'s
//What the last swfsThaw() that returned true made of its entries, into *out_result.  Complete once that thaw is over
//(swfsIsFrozen() false, or swfsThaw() back from a wait): until then the entries the thaw has yet to make count as
//num_created.  false, and *out_result untouched, before the mount's first thaw
SWFS_API_FN bool		swfsGetThawResult		(SWFSHandle swfs_handle, SWFSThawResult *out_result);
//The source changed and nothing is committed: what swfsThaw() does for the paths it is given once its entries are
//applied, with no freeze.  files: a linked list of the paths that changed in the source, as swfsThaw() takes them; only
//path is read.  Each directory concerned is listed again from the source (fill_dir_begin) and the driver is told to
//drop what it has cached of it:
// - a path that names a file: the file takes the source's size and times and is read from the source again, or goes
//   if the source no longer lists it.  The other names of its directory are left as they are
// - a path that names a directory: the same for every file in it and in every directory below it that has been
//   listed; names the source gained come, directories it lost go once nothing of the user's is left in them
// - a path that names nothing in the tree: the directory it would be in - or the nearest one above that is there - is
//   listed again, that directory alone, so the name comes if the source has it
//Nothing of the user's is touched and the modified list is as it was: a file or directory with a change not committed
//keeps it, a deletion not committed stays one, a file the user moved stays where it is.  A source file with no write
//time of its own takes the time of this call where a path names it (SOURCE FILE TIMES).
//The client's part is swfsThaw()'s (THE CLIENT'S PART, MOVED FILES AND THE THAW): fill_dir_begin, read_file and
//read_files answer from the source as it is now from before this is called, and a read with SWFSReadFlag_MovedSource
//from the source as it was until this has returned - a file the user moved that is still read at a path named here
//is copied in first, by such reads.
//wait_ms and the return value: as swfsThaw()'s.  true with a wait: done, and the driver caught up with it.  false: it
//does not happen - frozen (name the paths in the thaw instead), a freeze, thaw or invalidate on its way or one the
//driver has not caught up with yet, no source to list (fill_dir_begin), read only, no driver attached, a moved file
//that could not be read.  swfsIsFrozen() is not true for it at any point.  One that the store's close or a crash
//cuts short is not taken up again at the next mount: what did not return true is asked for again
SWFS_API_FN bool		swfsInvalidate			(SWFSHandle swfs_handle, const SWFSFile *files, int wait_ms);
SWFS_API_FN bool		swfsIsFrozen			(SWFSHandle swfs_handle);
SWFS_API_FN swfs_u32	swfsGetFrozenFileList	(SWFSHandle swfs_handle, SWFSDataCBFn *cb_fn, void *cb_user_data);
//num_bytes of a frozen file's snapshot from offset, both multiples of 2^SWFS_BUFF_ALIGN_LG2 (SWFSResult_RangeNotAligned
//otherwise), the range clamped to the file - so the last block's read delivers what is left of the file.  The read moves
//whole blocks: cb_fn's first call asks for the clamped range rounded up to one (aligned, as every IO buffer), the second
//hands back the bytes delivered at its start.  Returns that count: 0 at or past the end, or for a file not frozen or
//frozen without bytes of its own (changed only in name or attributes: its bytes are the source's)
SWFS_API_FN size_t		swfsReadFrozenFile		(SWFSHandle swfs_handle, const swfs_utf8 *path, swfs_u16 path_len, swfs_u64 offset, size_t num_bytes, SWFSDataCBFn *cb_fn);
//The modified list: what exists and has changed since the thaw that last named it, and a Deleted entry for what was
//deleted.  Deleted entries are of the source's files and directories only - ones a listing or a thaw gave, or a freeze
//listed and is holding for the client to commit - under the path the source has them at.  A file or directory the user
//made and deleted again with no commit between (a build's temporary files) was never the source's and leaves no entry,
//wherever it was renamed or moved to in between; notify_create and notify_delete still say both
//The list is made of what swfs holds, and swfs only learns of a write from the driver, which keeps what applications
//write in its cache and writes it back when it sees fit, seconds later: a file written in place (appended to, written
//over without being truncated or made again) is not in the list until then, nor has it the size and the time of that
//write.  A file made, deleted, renamed or truncated is, the driver asks swfs for those.  A client that wants the list
//as of now calls swfsWriteBack() first
SWFS_API_FN swfs_u32	swfsGetModifiedFileList	(SWFSHandle swfs_handle, SWFSDataCBFn *cb_fn, void *cb_user_data);
//Has the driver write back what applications have written through the mount until it owes nothing, as swfsFreeze() and
//swfsThaw() do before they take anything: swfs then knows every write that was completed at the call, and
//swfsGetModifiedFileList() lists it.  The applications' writes are held meanwhile and go on when it returns.  With
//nothing to write back it costs one request to the driver.
//Returns false if the driver request fails, outstanding work makes no new low for 10 s (even after partial progress),
//or the work thread is stopped or is the caller.  True without a driver (read only), which owes nothing.
//Any thread except swfs's callbacks, one at a time; callbacks must not wait for work they are needed to complete
SWFS_API_FN bool		swfsWriteBack			(SWFSHandle swfs_handle);
//The children of the directory at path as swfs holds them now, from its own tree: neither the driver nor the source is
//asked, nothing is listed that was not, no time changes.  It is what a listing through the mount shows of a directory
//that was listed (SWFSDirListFlag_Listed), and only what swfs happens to hold of one that was not: what the user made
//there, and what a thaw or a lookup by name brought.  For a client that checks the mount against its source without
//going through the file system.
//cb_fn is called twice, as for swfsGetModifiedFileList(): to size the buffer, then with it filled, a linked list of
//SWFSFile whose path is the child's name alone and whose mod_flags are SWFSDirListFlag_* (source_path is NULL).  It is
//not called for a directory without children.  *out_dir_flags, when given, takes the directory's own flags.
//Returns the number of children, or SWFS_DIR_LIST_NO_DIR: no directory is at path, or cb_fn gave no buffer.
//Any thread, several at once; it waits for a freeze or a thaw that is being made
static const swfs_u32 SWFSDirListFlag_Directory	= 1u << 0;
static const swfs_u32 SWFSDirListFlag_Listed	= 1u << 1;	//a directory whose listing swfs holds: the source was asked for it, or the user made it
static const swfs_u32 SWFSDirListFlag_Modified	= 1u << 2;	//it is in the modified list
#define SWFS_DIR_LIST_NO_DIR	(~(swfs_u32)0)
SWFS_API_FN swfs_u32	swfsGetDirList			(SWFSHandle swfs_handle, const swfs_utf8 *path, SWFSDataCBFn *cb_fn, void *cb_user_data, swfs_u32 *out_dir_flags);
SWFS_API_FN bool		swfsResetCache			(SWFSHandle swfs_handle);
//must be called from fill_dir() callback, any number of times for one directory.  True: the files are taken, all of
//them.  False: none is (the call is not from a fill_dir() callback, or there is no memory)
SWFS_API_FN bool		swfsFillDirAddFiles		(SWFSHandle swfs_handle, const SWFSFile *first_file);

SWFS_API_END

#endif //SWFS_H_

