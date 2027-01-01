---
type: feature
---

- `lore-server`: The AWS store plugin accepts `s3_profile` and `dynamodb_profile` to select
  static keys from the shared AWS credentials file per client. Clients without a profile
  use the default credential chain.
