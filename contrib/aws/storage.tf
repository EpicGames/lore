# =============================================================================
# S3 — Fragment payloads (immutable store)
# =============================================================================

# force_destroy defaults to false — the bucket cannot be destroyed with data inside.
# For dev/test teardown, set force_destroy = true or empty the bucket before destroy.
resource "aws_s3_bucket" "fragments" {
  bucket_prefix = "${local.name}-fragments-"
  tags          = local.tags
}

resource "aws_s3_bucket_versioning" "fragments" {
  bucket = aws_s3_bucket.fragments.id
  versioning_configuration { status = "Enabled" }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "fragments" {
  bucket = aws_s3_bucket.fragments.id
  rule {
    apply_server_side_encryption_by_default { sse_algorithm = "AES256" }
  }
}

resource "aws_s3_bucket_public_access_block" "fragments" {
  bucket                  = aws_s3_bucket.fragments.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_lifecycle_configuration" "fragments" {
  bucket = aws_s3_bucket.fragments.id

  rule {
    id     = "abort-incomplete-multipart"
    status = "Enabled"
    filter {}
    abort_incomplete_multipart_upload {
      days_after_initiation = 7
    }
  }
}

# =============================================================================
# DynamoDB — Fragment associations
# Key schema from lore-aws/src/store/immutable_store.rs
# =============================================================================

resource "aws_dynamodb_table" "fragments" {
  name         = "${local.name}-fragments"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "hash"
  range_key    = "repository_context"

  attribute {
    name = "hash"
    type = "B"
  }
  attribute {
    name = "repository_context"
    type = "B"
  }

  point_in_time_recovery { enabled = true }

  tags = local.tags
}

# =============================================================================
# DynamoDB — Fragment state (hash-only key, no sort key)
# A row's presence means the hash exists; the row also carries obliteration state.
# Key schema from lore-aws/src/store/immutable_store.rs
# =============================================================================

resource "aws_dynamodb_table" "fragment_state" {
  name         = "${local.name}-fragment-state"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "hash"

  attribute {
    name = "hash"
    type = "B"
  }

  point_in_time_recovery { enabled = true }

  tags = local.tags
}

# =============================================================================
# DynamoDB — Fragment metadata (legacy, adopted rather than created)
#
# The fragment now travels on the S3 object, so a new deployment has no metadata
# table and needs none. A deployment holding objects written before that change
# still does: set var.fragment_metadata_table to the table it already has and the
# server falls back to it for objects carrying no metadata of their own.
#
# This is a lookup, not a resource — the table is never created here, and the plan
# fails if the named one does not exist.
# =============================================================================

data "aws_dynamodb_table" "fragment_metadata" {
  count = var.fragment_metadata_table == null ? 0 : 1
  name  = var.fragment_metadata_table
}

# Earlier revisions of this example created the metadata table themselves, as
# aws_dynamodb_table.metadata. Dropping that resource would destroy the table on the
# next apply, taking with it the only description of every object stored the old way.
# This drops it from state and leaves the table standing; adopt it through
# var.fragment_metadata_table. Delete this block once applied.
removed {
  from = aws_dynamodb_table.metadata

  lifecycle {
    destroy = false
  }
}

# =============================================================================
# DynamoDB — Mutable store (branch pointers)
# Key schema from lore-aws/src/store/mutable_store.rs
# =============================================================================

resource "aws_dynamodb_table" "mutable" {
  name         = "${local.name}-mutable"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "repository_id"
  range_key    = "key"

  attribute {
    name = "repository_id"
    type = "B"
  }
  attribute {
    name = "key"
    type = "B"
  }

  point_in_time_recovery { enabled = true }

  tags = local.tags
}

# =============================================================================
# DynamoDB — Distributed locks
# Key schema + GSIs from lore-aws/src/store/lock_store.rs
# =============================================================================

# NOTE: Table-level hash_key/range_key emits a deprecation warning suggesting key_schema,
# but key_schema blocks don't exist at the table level in the provider schema (only in GSIs).
# The warning is premature — no migration path exists yet for table primary keys.

# Deletion protection disabled for teardown convenience.
# Production: add deletion_protection_enabled = true to each table.

resource "aws_dynamodb_table" "locks" {
  name         = "${local.name}-locks"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "hash"
  range_key    = "repositoryBranch"

  attribute {
    name = "hash"
    type = "B"
  }
  attribute {
    name = "repositoryBranch"
    type = "B"
  }
  attribute {
    name = "ownerId"
    type = "S"
  }
  attribute {
    name = "repository"
    type = "B"
  }
  attribute {
    name = "branch"
    type = "B"
  }
  attribute {
    name = "description"
    type = "S"
  }

  global_secondary_index {
    name            = "owner-repo-branch"
    projection_type = "ALL"

    key_schema {
      attribute_name = "ownerId"
      key_type       = "HASH"
    }
    key_schema {
      attribute_name = "repositoryBranch"
      key_type       = "RANGE"
    }
  }

  global_secondary_index {
    name            = "repo-branch"
    projection_type = "ALL"

    key_schema {
      attribute_name = "repository"
      key_type       = "HASH"
    }
    key_schema {
      attribute_name = "branch"
      key_type       = "RANGE"
    }
  }

  global_secondary_index {
    name            = "repo-branch-description"
    projection_type = "ALL"

    key_schema {
      attribute_name = "repositoryBranch"
      key_type       = "HASH"
    }
    key_schema {
      attribute_name = "description"
      key_type       = "RANGE"
    }
  }

  point_in_time_recovery { enabled = true }

  tags = local.tags
}

# =============================================================================
# DynamoDB — Causal locks
# One item per (repository, scope, file) carrying both the lock and the chain
# latest, and one backfill marker per repository. Layout from
# lore-aws/src/store/causal_lock_store.rs.
# Both indexes are sparse and KEYS_ONLY: an item is in `held` while it carries a
# lock and in `scope` while it carries a latest entry or a pending mark. Each index
# partition key carries one of 64 shards. `held`'s sort key `hs` is the scope id,
# the holder branch id and the file id, so a scope's or a branch's locks list by
# its prefix.
# =============================================================================

resource "aws_dynamodb_table" "causal_locks" {
  name         = "${local.name}-causal-locks"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "k"

  attribute {
    name = "k"
    type = "B"
  }
  attribute {
    name = "hp"
    type = "B"
  }
  attribute {
    name = "hs"
    type = "B"
  }
  attribute {
    name = "sp"
    type = "B"
  }
  attribute {
    name = "ss"
    type = "B"
  }

  global_secondary_index {
    name            = "held"
    projection_type = "KEYS_ONLY"

    key_schema {
      attribute_name = "hp"
      key_type       = "HASH"
    }
    key_schema {
      attribute_name = "hs"
      key_type       = "RANGE"
    }
  }

  global_secondary_index {
    name            = "scope"
    projection_type = "KEYS_ONLY"

    key_schema {
      attribute_name = "sp"
      key_type       = "HASH"
    }
    key_schema {
      attribute_name = "ss"
      key_type       = "RANGE"
    }
  }

  point_in_time_recovery { enabled = true }

  tags = local.tags
}
