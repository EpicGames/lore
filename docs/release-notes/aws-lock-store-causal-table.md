---
type: feature
---

- `lore-server`: The `aws` lock store plugin takes an optional `causal_dynamodb_table` setting,
  the `DynamoDB` table of the causal lock store. With it set, the server builds the causal lock
  store over that table and refuses to start if the table doesn't exist. Unset, the server builds
  no causal lock store. The causal lock store serves no lock request in this release.
- `contrib/aws`: Terraform creates the causal lock table, `<name>-causal-locks`, grants the
  server's task role access to it, and passes it to the server as `causal_dynamodb_table`.
