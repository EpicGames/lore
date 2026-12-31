# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import re
from subprocess import CalledProcessError


class ServerException(Exception): ...


class LoreException(Exception):
    """A failed Lore command. `returncode` is its exit status where the command ran."""

    returncode: int | None = None


class ServerConnectionError(LoreException): ...


class UnknownLoreError(LoreException): ...


class CommitFailed(LoreException): ...


class RepositoryAlreadyExistsError(LoreException): ...


class UninitializedRepositoryError(LoreException): ...


class ImproperArgumentsError(LoreException): ...


class NotFound(LoreException): ...


class RevisionNotFound(NotFound): ...


class FileNotFound(NotFound):
    """Raised when a command names a path the revision it reads does not hold,
    whether the path was never added or was deleted."""


class AddressNotFound(NotFound):
    """Raised when the store holds no content for an address, as after an obliterate."""


class BranchBehindLatest(LoreException): ...


class CaseMismatch(LoreException): ...


class CaseVariantConflict(LoreException): ...


class LocalChanges(LoreException): ...


class LocalModificationsError(LocalChanges):
    """Tracked files have been locally modified and the operation refuses to
    proceed without `--force`. Subclass of `LocalChanges` so existing call
    sites that catch `LocalChanges` keep working."""


#: The exit status of a command refused by local modifications.
LOCAL_MODIFICATIONS = 44

#: The exit status of a command refused because a branch's latest revision has moved on.
BRANCH_ADVANCED = 41

#: The exit status of a command refused by a divergent history.
DIVERGENT = 42

#: The exit status of a command refused for its arguments.
INVALID_ARGUMENTS = 3

#: The exit status of a command naming a path that holds nothing it can use.
INVALID_PATH = 4

#: The exit status of a lock acquisition denied as the branch is behind a file's chain latest.
LOCK_CHAIN_BEHIND = 201

#: The exit status of a lock acquisition denied as another holder holds a file's lock.
LOCK_CONTENTION = 202

#: The exit status of a lock acquisition denied as a file's history can't be placed.
LOCK_INDETERMINATE = 203

#: The exit status of a command naming a lock that isn't held for the caller.
LOCK_NOT_FOUND = 91

#: The exit status of a command line the argument parser rejects.
USAGE_ERROR = 2

#: The exit status of a command naming a path that is not a link.
NOT_A_LINK = 6

#: The exit status of a command that needs a remote the repository has none of.
NO_REMOTE = 111

#: The exit status of a command run with `--no-block` that found the instance in use.
WOULD_BLOCK = 55

#: The exit status of a command refused because a branch already exists.
BRANCH_ALREADY_EXISTS = 57

#: The exit status of a command refused because the target name or resource already exists.
ALREADY_EXISTS = 59

#: The exit status of a command that names a resource the remote doesn't hold.
NOT_FOUND = 79

#: The exit status of a command that names a revision the repository doesn't hold.
REVISION_NOT_FOUND = 88

#: The exit status of a command that names a repository the remote doesn't hold.
REPOSITORY_NOT_FOUND = 89

#: The exit status of an operation the remote or the environment doesn't support.
NOT_SUPPORTED = 9

#: The exit status of a command the remote refuses for the caller's identity.
NOT_AUTHENTICATED = 16

#: The exit status of a command the remote refuses for the caller's permissions.
NOT_AUTHORIZED = 17

#: The exit status of a command refused for a size over its limit.
OVERSIZED = 118

#: The exit status of an internal error, `Internal`: -1 as a `u8`.
INTERNAL = 255


class FileAlreadyExist(LoreException): ...


class LockInvalidPath(LoreException): ...


class UserNotAuthenticated(LoreException): ...


class LockQueryFailed(LoreException): ...


class InvalidBranch(LoreException): ...


class BranchError(LoreException): ...


class ZeroRevisionError(BranchError): ...


class DeleteCurrentError(BranchError): ...


class DeleteDefaultError(BranchError): ...


class DeleteProtectedError(BranchError): ...


class ProtectedError(BranchError): ...


class BranchDivergedError(BranchError): ...


class BranchAlreadyExistsError(BranchError): ...


class BisectError(LoreException): ...


class BisectDivergentRevisions(BisectError): ...


class NotInProgress(LoreException): ...


class ServiceCallError(LoreException): ...


class ExistingSharedStore(LoreException): ...


class PathExistChildrenLinkError(LoreException): ...


class NestedLinkError(LoreException): ...


class NestedRepositoryError(LoreException): ...


class PathExistLinkError(LoreException): ...


class MissingSharedStore(LoreException): ...


class InvalidRepositoryPath(LoreException): ...


class WrongSharedStoreRemote(LoreException): ...


class LocalMutableStoreWithSharedStore(LoreException): ...


class BranchAdvanced(LoreException): ...


class NothingStagedError(LoreException): ...


class LinkConflicts(LoreException): ...


class UnresolvedConflictError(CommitFailed): ...


class NotALinkError(LoreException): ...


class LinkNotFoundError(LoreException): ...


class LinkDivergedError(LoreException):
    """Raised when a push stops at a link whose branch has newer revisions on
    the remote than the local history holds."""


class OverlappingLinkError(LoreException): ...


class OverlappingMountError(LoreException): ...


class NotALayerError(LoreException): ...


class BadSharedStoreRemoteUrl(LoreException): ...


class MissingIdentityError(LoreException):
    """Raised when a commit-producing operation runs without a configured
    identity (no --identity arg, no config.toml identity, no cached auth)."""


class NotAuthenticatedError(LoreException):
    """Raised when an operation needs authentication the caller does not have,
    e.g. a server-hitting command run against an auth-configured server with no
    stored token (logged out)."""


class NotSupportedError(LoreException):
    """Raised when an operation is not supported in the current environment,
    e.g. an auth command run against a server with no auth endpoint
    configured."""


class VfsOutsideServiceError(LoreException):
    """A virtual-filesystem instance created or loaded by a process that is not
    the service, which is the only process allowed to serve its mount."""


# The refusal carries one message for SWFS and FUSE alike, so both names catch it.
SwfsOutsideServiceError = VfsOutsideServiceError
FuseOutsideServiceError = VfsOutsideServiceError


class MountsBusyError(LoreException):
    """A service stop refused because something holds one of its mounts."""


class LinkPinsDivergeError(LoreException):
    """The mounts of one linked repository disagree on their pin."""


ERROR_MAP: list[tuple[str | re.Pattern, type[LoreException]]] = [
    # A refused revision specifier carries "Failed to find revision" on its
    # trace, which a pattern below matches, so the refusal is named here by the
    # one string only it carries rather than by the generic "Operation not
    # supported" further down.
    ("partial revision hash signature", NotSupportedError),
    ("is still in conflict", UnresolvedConflictError),
    ("Unable to commit", CommitFailed),
    ("Failed to connect to repo", ServerConnectionError),
    ("Repository already exist", RepositoryAlreadyExistsError),
    (re.compile(r"error: the argument.*cannot be used with"), ImproperArgumentsError),
    ("expected a non-negative integer", ImproperArgumentsError),
    ("metadata set requires <key> <value> pairs", ImproperArgumentsError),
    ("Repository not found", UninitializedRepositoryError),
    ("Failed to find revision", RevisionNotFound),
    ("revision not found:", RevisionNotFound),
    # Matched on the reported error line rather than as a bare substring: the
    # patterns here are tested against the whole output, and `Root file not
    # found:` from a clone naming a missing root path would otherwise be
    # reported as this, which it is not.
    (re.compile(r"\[Error\] file not found:"), FileNotFound),
    ("Not found", NotFound),
    ("Branch behind latest revision", BranchBehindLatest),
    ("Multiple files with case-only differences", CaseVariantConflict),
    ("A name case mismatch", CaseMismatch),
    ("File has local changes", LocalChanges),
    ("File already exist", FileAlreadyExist),
    ("Invalid path:", LockInvalidPath),
    # Strict-forward (UCS-20162) preserves the inner typed variant for lock-path
    # validation failures, so the user-facing `[Error] ...` now shows the
    # discrete type's Display instead of the previous contextual collapse.
    ("invalid path:", LockInvalidPath),
    ("Node not found", LockInvalidPath),
    ("Failed to resolve user id", UserNotAuthenticated),
    ("Failed to query lock status", LockQueryFailed),
    ("Invalid branch:", InvalidBranch),
    ("Unable to create a branch without a previous revision", ZeroRevisionError),
    ("Cannot delete the current branch", DeleteCurrentError),
    ("Unable to delete default branch", DeleteDefaultError),
    ("Unable to delete a protected branch", DeleteProtectedError),
    ("Not authorized to access repository", ProtectedError),
    ("Branch has diverged", BranchDivergedError),
    ("Failed to find path between", BisectDivergentRevisions),
    ("No merge is in progress", NotInProgress),
    ("Failed to send command to Lore service because", ServiceCallError),
    ("Found existing shared store at ", ExistingSharedStore),
    ("Link path already has children", PathExistChildrenLinkError),
    ("Link path is already a link", PathExistLinkError),
    ("Nested link", NestedLinkError),
    ("path is a nested repository", NestedRepositoryError),
    ("A shared store was supposed to exist at", MissingSharedStore),
    ("Invalid repository path", InvalidRepositoryPath),
    ("Loading the shared store for a repo with remote url", WrongSharedStoreRemote),
    ("has conflicts that must be resolved directly", LinkConflicts),
    (
        "local mutable store but is configured to use a shared store",
        LocalMutableStoreWithSharedStore,
    ),
    ("The branch's latest revision has moved on", BranchAdvanced),
    ("Nothing staged for commit", NothingStagedError),
    ("Path is not a link", NotALinkError),
    ("Link not found", LinkNotFoundError),
    ("Can't push the link at", LinkDivergedError),
    ("overlaps the link already mounted at", OverlappingLinkError),
    ("overlaps the link mounted at", OverlappingMountError),
    ("overlaps the layer mounted at", OverlappingMountError),
    ("Path is not a layer", NotALayerError),
    ("Failed to connect to remote URL", BadSharedStoreRemoteUrl),
    ("Local modifications prevent synchronization", LocalModificationsError),
    ("No commit identity configured", MissingIdentityError),
    ("Operation not supported", NotSupportedError),
    ("Not authenticated", NotAuthenticatedError),
    (
        "Attempting to create an SWFS instance outside the service",
        SwfsOutsideServiceError,
    ),
    (
        "Attempting to create a virtual-filesystem instance outside the service",
        VfsOutsideServiceError,
    ),
    ("without using the service", VfsOutsideServiceError),
    ("Mounts are busy:", MountsBusyError),
    ("disagree on their revision, branch or flags", LinkPinsDivergeError),
    ("invalid arguments:", ImproperArgumentsError),
    ("Address not found", AddressNotFound),
]


def get_error_type(e: CalledProcessError) -> type[LoreException]:
    if e.returncode == BRANCH_ALREADY_EXISTS:
        return BranchAlreadyExistsError
    output = (e.stdout or "") + (e.stderr or "")
    for pattern, error_class in ERROR_MAP:
        if isinstance(pattern, re.Pattern):
            if re.search(pattern, output):
                return error_class
        elif pattern in output:
            return error_class
    return UnknownLoreError
