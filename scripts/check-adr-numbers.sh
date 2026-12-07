#!/usr/bin/env bash
#
# scripts/check-adr-numbers.sh — Check that decision records have unique numbers.
#
# Each decision record is named `NNNNN-<slug>.md`, and no two records share a
# number. The check fails when two or more records share a number, naming the
# number and the files, and when a file in a decisions directory does not match
# the pattern. `README.md` and `adr-template.md` are the only other files a
# decisions directory may hold. Hidden files, such as `.DS_Store`, and
# subdirectories of a decisions directory are not checked, and hidden
# directories are not searched.
#
# Needs only bash 3.2 or later, dirname, find, sort and uniq, so it runs
# wherever the docs checks run, macOS included.
#
# Exit codes:
#   0  Every record has a well-formed name and a number of its own.
#   1  A number is shared, or a file is misnamed.
#   2  The root or its `docs/developing/decisions` does not exist, or the
#      check itself failed.
#
# Usage: bash scripts/check-adr-numbers.sh [root]
#
# Checks every directory named `decisions` under each top-level directory of
# the root whose name starts with `docs`. `docs/developing/decisions` must be
# one of them. The root defaults to the repository root; a test passes a
# scratch directory instead.
#
# Reference: docs/developing/doc-standards/tools/README.md

set -Eeuo pipefail
shopt -s nullglob
# A command that fails unexpectedly is an error of the check, not a finding.
trap 'exit 2' ERR

readonly NAME_PATTERN='^[0-9]{5}-[a-z0-9]+(-[a-z0-9]+)*\.md$'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
readonly REPO_ROOT

# FOUND is 1 once a check finds a misnamed file or a shared number.
FOUND=0

# err prints a single-line error to stderr.
err() {
    printf 'ERROR: %s\n' "$*" >&2
}

# check_dir checks one decisions directory. Prints each problem and sets FOUND
# to 1 when it finds any. It returns 0 either way: a caller that tested its
# status would turn off `set -e` and the ERR trap inside it.
#
# Args: $1 directory to check
check_dir() {
    local dir="$1"
    local -a records=() numbers=() shared
    local path name number

    for path in "${dir}"/*; do
        [[ -f "${path}" ]] || continue
        name="${path##*/}"
        case "${name}" in
            README.md | adr-template.md) continue ;;
        esac
        if [[ ! "${name}" =~ ${NAME_PATTERN} ]]; then
            err "${path}: name does not match NNNNN-<slug>.md"
            FOUND=1
            continue
        fi
        records+=("${path}")
        numbers+=("${name:0:5}")
    done

    # Indexed arrays only, and no expansion of an empty one: macOS ships bash
    # 3.2, which has no associative arrays and treats "${empty[@]}" as unbound.
    (( ${#numbers[@]} > 0 )) || return 0
    local duplicates
    duplicates="$(printf '%s\n' "${numbers[@]}" | sort | uniq -d)"
    [[ -n "${duplicates}" ]] || return 0
    while IFS= read -r number; do
        shared=()
        for path in "${records[@]}"; do
            name="${path##*/}"
            if [[ "${name:0:5}" == "${number}" ]]; then
                shared+=("${path}")
            fi
        done
        err "ADR number ${number} is shared by: $(join_paths "${shared[@]}")"
        FOUND=1
    done <<< "${duplicates}"
}

# join_paths prints its arguments separated by ", ".
join_paths() {
    local sep="" path
    for path in "$@"; do
        printf '%s%s' "${sep}" "${path}"
        sep=", "
    done
}

main() {
    local root="${1-${REPO_ROOT}}"
    if (( $# > 1 )) || [[ -z "${root}" ]]; then
        err "usage: check-adr-numbers.sh [root]"
        exit 2
    fi
    cd "${root}"
    if [[ ! -d "docs/developing/decisions" ]]; then
        err "docs/developing/decisions: no such directory"
        exit 2
    fi
    # A command substitution, not a process substitution, so that a failing
    # find fires the ERR trap. -H follows a docs tree that is a symlink.
    local found
    found="$(find -H docs* -name '.*' -prune -o -type d -name decisions -print | sort)"
    local -a dirs=()
    local found_dir
    while IFS= read -r found_dir; do
        dirs+=("${found_dir}")
    done <<< "${found}"

    # Exit rather than return a status: `main || ...` would turn off `set -e`
    # and the ERR trap inside it.
    local dir
    for dir in "${dirs[@]}"; do
        check_dir "${dir}"
    done

    if (( FOUND )); then
        printf '%s\n' "Name each record NNNNN-<slug>.md with a number of its own; a record whose number collides takes the next free one (docs/developing/decisions/README.md)." >&2
        exit 1
    fi
    printf 'ADR numbers: unique in %s\n' "${dirs[*]}"
}

main "$@"
