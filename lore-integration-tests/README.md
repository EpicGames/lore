# Lore Integration Tests

This module currently contains the following tests:

## AWS Store Tests

These tests exercise the AWS store against "real" AWS resources (where "real" in this case means
local approximations of S3 and DynamoDB). In this case we're using [MinIO](https://min.io/) as an
approximation of S3
and [DynamoDB-Local](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.html)
for DynamoDB.

### Running Locally

Due to their dependence on an external resource, the AWS store integration tests are gated behind a
Cargo feature to ensure that they are not run as part a normal `cargo test` invocation. Before
running the integration tests you must first ensure there are resources available to test against.
The easiest way to do this is use Docker Compose and the
provided [compose.yaml](./compose.yaml) to start up the necessary services:

From the root of the repo just run:

```shell
$ docker compose --file lore-integration-tests/compose.yaml up
```

This will start up both MinIO and DynamoDB local. MinIO will run on port 9000 with
its UI on port 9001 (accessible via http://localhost:9001/, the login info is found
in `MINIO_ROOT_USER` and `MINIO_ROOT_PASSWORD` in the docker-comppase.yaml file).

Once the services are up, run the tests from the root of the repo.
`scripts/lore-crate-flags/cargo.py` builds them through the compiler wrapper, as
[running-tests.md](../docs/developing/code-standards/running-tests.md) describes:

```shell
$ python3 scripts/lore-crate-flags/cargo.py test --package lore-integration-tests --features integration_tests
```

This will run *only* the integration tests. Some, those of the replication gRPC service among them,
start their own server and need none of the services above.

#### A Note on Storage

DynamoDB is configured to store everything in memory, so its contents will be wiped whenever the
container is restarted. Unfortunately MinIO does not have a comparable setting, so you'll probably
want to be sure to clear out the bucket contents over time if you're running tests frequently. This
can be done via the UI, or via
the [MinIO client](https://min.io/docs/minio/linux/reference/minio-mc.html) (`mc`).

```shell
$ MC_HOST_local=http://lorelocal:lorelocal@localhost:9000 mc rb --force --insecure local/lore-immutable-store-test
```
