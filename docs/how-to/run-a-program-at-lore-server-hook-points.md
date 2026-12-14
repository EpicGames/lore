# Run a program at Lore Server hook points

The `command` hook in `loreserver` runs a program you choose at the server's hook points, such as each [push](../glossary.md#push) to a branch, with the operation's inputs as the program's arguments. A program that runs before the operation decides whether it proceeds. A program that runs after it can record the operation or notify another system. Use this guide to protect `main` and `release/*` branches with a Python script, to keep an audit log of the branches the server creates with another, and to notify a service of each push with `curl`. The steps run on one Linux or macOS host. Lore's own [protected branches](../glossary.md#protected-branch) grant pushes by a permission in the caller's token; a script applies rules of your own, such as name patterns and a list of users.

## Prerequisites

- `loreserver` and `lore` of the same release, and a server you can stop and start again. See [Deploy a local Lore Server](deploy-local-lore-server.md).
- Python 3 as `python3` on the server's `PATH`, and `curl`. The scripts use only Python's standard library.

## Steps

1. **Write the branch protection script.**

    The script refuses a push to `main` or a `release/*` branch, and the creation or deletion of such a branch, by a user who isn't in `ALLOWED_USERS`. To refuse, it prints the reason, which the client shows, and exits with status `1`. It also refuses when the branch name is empty, as it is for a client that calls the `urc.rpc` RPCs, on which the server sets no branch name, so the protection fails closed. Each argument is a `name=value` pair, split at its first `=`, so a branch name that starts with `-` or holds `=` stays a value.

    Create the directory for this guide's files, then create `~/lore-hooks/protect-branches.py`:

    ```bash
    mkdir -p ~/lore-hooks
    ```

    ```python
    #!/usr/bin/env python3
    """Refuse a change to a protected branch by a user not on the allowed list.

    Arguments: branch=<branch name> user=<identity>
    """
    import sys
    from fnmatch import fnmatchcase

    PROTECTED_BRANCHES = ["main", "release/*"]
    ALLOWED_USERS = {"release-bot", "alice@example.com"}

    fields = {}
    for arg in sys.argv[1:]:
        name, _, value = arg.partition("=")
        fields[name] = value
    branch = fields.get("branch", "")
    user = fields.get("user", "")

    if not branch:
        print("Refused: the request carries no branch name.")
        sys.exit(1)
    if any(fnmatchcase(branch, pattern) for pattern in PROTECTED_BRANCHES):
        if user not in ALLOWED_USERS:
            print(f"Refused: {branch} is a protected branch, and {user} can't change it.")
            sys.exit(1)
    ```

    To check a push with a service you already run, the script can call it itself, for example with `urllib.request`, as long as it finishes within the entry's `timeout_ms`.

2. **Write the audit script.**

    The script appends one line, a JSON object, to the file its `log=` argument names: the UTC time and the other arguments. Create `~/lore-hooks/audit-branch-create.py`:

    ```python
    #!/usr/bin/env python3
    """Append a line for a created branch to an audit log, as a JSON object.

    Arguments: log=<file> user=<identity> repository=<ID> branch=<name> branch_id=<ID>
    """
    import json
    import sys
    from datetime import datetime, timezone

    fields = {}
    for arg in sys.argv[1:]:
        name, _, value = arg.partition("=")
        fields[name] = value
    log = fields.pop("log")

    record = {"time": datetime.now(timezone.utc).isoformat(timespec="seconds"), **fields}
    with open(log, "a", encoding="utf-8") as file:
        file.write(json.dumps(record) + "\n")
    ```

3. **Make the scripts executable.**

    The server starts each script directly, without a shell, and refuses to start when a program isn't executable by its user:

    ```bash
    chmod +x ~/lore-hooks/protect-branches.py ~/lore-hooks/audit-branch-create.py
    ```

4. **Write the settings file.**

    Enable the hook in a settings file: an environment variable can't enable a hook. This command writes the hook's tables to `local.toml` in a config directory for this guide, `~/lore-hooks/config`, with the shell's absolute paths filled in, since every `program` is an absolute path. To add them to the config directory your server already uses, such as `/opt/loreserver/config`, change the path. Run the command once: a second run appends the tables again, and the server doesn't start with a table defined twice. To change a setting, edit the file.

    ```bash
    mkdir -p ~/lore-hooks/config
    cat >> ~/lore-hooks/config/local.toml <<EOF
    [hooks.command]
    enabled = true

    [[hooks.command.run]]
    hook_points = ["BranchPush", "BranchCreate", "BranchDelete"]
    handler = "pre"
    program = "$HOME/lore-hooks/protect-branches.py"
    args = ["branch={metadata:branch_name}", "user={user}"]

    [[hooks.command.run]]
    hook_points = ["BranchCreate"]
    handler = "post"
    program = "$HOME/lore-hooks/audit-branch-create.py"
    args = [
        "log=$HOME/lore-hooks/branches-created.log",
        "user={user}",
        "repository={repository}",
        "branch={metadata:branch_name}",
        "branch_id={branch}",
    ]

    [[hooks.command.run]]
    hook_points = ["BranchPush"]
    handler = "post"
    program = "$(command -v curl)"
    args = [
        "--silent", "--show-error", "--fail", "--max-time", "4",
        "--data-urlencode", "repository={repository}",
        "--data-urlencode", "branch={metadata:branch_name}",
        "--data-urlencode", "revision_number={revision_number}",
        "--data-urlencode", "user={user}",
        "https://ci.example.com/lore/pushed",
    ]
    EOF
    ```

    The pre entry runs the protection script before each push, branch creation and branch deletion. It runs at `BranchCreate` as well as `BranchPush`, because a client can create a branch at a revision the server already holds, which needs no push. The first post entry runs the audit script after the server creates a branch, and the client doesn't wait for it. The second runs `curl` itself after each push, with the push's inputs in its arguments, to notify another system. `https://ci.example.com/lore/pushed` is an example address: replace it with your service's endpoint. Each `--data-urlencode name=value` argument sends its value as text, encoded for the form body, so a value that starts with `-` or holds `@` stays a value. `--max-time 4` ends `curl` before the entry's 5-second `timeout_ms`, and a failed notification is only logged. The server sets `{metadata:branch_name}` on the v1 branch RPCs, which the Lore CLI calls. The branch name and other values come from the client, so read [Client-controlled values](../reference/lore-server-config.md#client-controlled-values) before a script trusts them.

    For every field and placeholder, see [Command hook settings](../reference/lore-server-config.md#command-hook-settings) and [Command hook placeholders](../reference/lore-server-config.md#command-hook-placeholders).

5. **Start the server with the settings file.**

    Pass the config directory with `--config`. `RUST_LOG` adds a log line for each run the hook allows. Without it, the server logs only refusals, failures and timeouts:

    ```bash
    RUST_LOG=warn,lore_server::hooks::command=debug loreserver --config ~/lore-hooks/config
    ```

    The server checks the settings and each program when it starts. When one is wrong, it stops with `Failed to create hooks from configuration` and a message that names the field or the `run[<index>]` entry at fault. The rules are in [Command hook settings](../reference/lore-server-config.md#command-hook-settings). When nothing runs and the server logs nothing for the hook, it didn't read `enabled = true`: set it in `local.toml` or in the file of the environment `--env` selects, in the directory `--config` names.

6. **Push to a protected branch.**

    In another terminal, create a repository on the server, then commit a file and push it to `main`:

    ```bash
    mkdir ~/protected-demo && cd ~/protected-demo
    lore repository create lore://127.0.0.1:41337/protected-demo
    echo "Hello, hooks" > hello.txt
    lore stage hello.txt
    lore commit "Add hello.txt"
    lore push
    ```

    The push fails with exit code 17, and `lore` prints the script's reason in its error:

    ```text
    Pushing 1 fragment(s)
    Pushed 1 fragment(s), 124 bytes
    Pushing 41362ac8b07726c83acdf7234919dbd35afcd26611223040463a5d3952ece614 to branch main
    [Error] Not authorized to access repository
      at … - Refused: main is a protected branch, and <unknown> can't change it.
    ```

    The lines that name where in `lore` the error passed are left out here. The server logs a warning, `hooks.command run did not succeed`, with `result` set to `refused`, the exit status and what the script wrote to standard error.

    The user is `<unknown>` because this server doesn't authenticate its callers. `{user}` is an identity the server can trust only with [`[server.auth]`](../reference/lore-server-config.md#authentication). Without it, every caller is `<unknown>`, or the identity an unsigned token claims with [`server.trust_unsigned_identity`](../reference/lore-server-config.md#unsigned-identity), so put identities in `ALLOWED_USERS` only on a server that verifies tokens.

7. **Push to a branch that isn't protected.**

    ```bash
    lore branch create feature/hello
    echo "Hello from a feature branch" > feature.txt
    lore stage feature.txt
    lore commit "Add feature.txt"
    lore push
    ```

    The server creates the branch and accepts the push. `lore push` prints:

    ```text
    Creating branch feature/hello at 41362ac8b07726c83acdf7234919dbd35afcd26611223040463a5d3952ece614
    Pushing 1 fragment(s)
    Pushed 1 fragment(s), 235 bytes
    Pushing 3d9b87a9f0d169933150ddf2547ee6d0735ef93b36e75b7763c0d9bf4e64552a to branch feature/hello
    Pushed revision 2 -> 3d9b87a9f0d169933150ddf2547ee6d0735ef93b36e75b7763c0d9bf4e64552a to branch feature/hello
    ```

    The server logs `hooks.command program exited with status 0` for each run: the protection script at `BranchCreate` and at `BranchPush`, and the audit script after the branch is created. Until you replace the example address, `curl` can't reach it after the push: the server logs `hooks.command run did not succeed` with `curl`'s error, and the push still succeeds. Your endpoint receives the push as a form body, such as:

    ```text
    repository=01a2707b50bd77b896980a5ed5314f4a&branch=feature%2Fhello&revision_number=2&user=%3Cunknown%3E
    ```

    The refused push in the previous step sent nothing, because a post entry runs only after the operation succeeds.

8. **Read the audit log.**

    ```bash
    cat ~/lore-hooks/branches-created.log
    ```

    It has a line for `feature/hello`, and none for `main`, which the server creates with the repository at `RepositoryCreate`, not at `BranchCreate`:

    ```text
    {"time": "2026-12-13T17:37:43+00:00", "user": "<unknown>", "repository": "01a2707b50bd77b896980a5ed5314f4a", "branch": "feature/hello", "branch_id": "01a2707b5e6f72f4af22ad81c3e816c7"}
    ```

    A branch creation the protection script refuses has no line, because a post entry runs only after the operation succeeds. When the audit script fails, for example because it can't write the log file, the server logs a warning with the script's standard error, and the client never sees it.

9. **Adapt the entries to your server.**

    Restart the server after each change to the settings. A change to a script applies from its next run.

    - **Windows:** The server can't start a script file as `program`. Set `program` to the Python interpreter, such as `'C:\Program Files\Python313\python.exe'` in single quotes, so TOML reads each backslash as itself, and pass the script's path as the first string in `args`.
    - **Refusal status:** To answer the client with another status than `PERMISSION_DENIED`, set `refuse_status` on the pre entry. `lore` prints the script's reason with every status but `UNAVAILABLE`. It retries a refusal with `UNAVAILABLE` a few times and one with `RESOURCE_EXHAUSTED` for several minutes, and each retry runs the script again.
    - **Timeouts:** Each run has `timeout_ms`, 5000 by default and at most 30000. A pre-handler run still going at its timeout refuses with `UNAVAILABLE`: the server logs `result` set to `timeout`, and `lore` reads the refusal as a lost connection, retries, and reports `Disconnected from server`. On Windows the server stops only the program at a timeout, and processes it started keep running. See [Command hook timeouts and concurrency](../reference/lore-server-config.md#command-hook-timeouts-and-concurrency).
    - **Secrets:** Keep them out of `args`, which other users of the host can read in the process list. Put them in a file only the server's user can read, and have the script read it.

## Result

The server refuses pushes to protected branches, and their creation and deletion, by users who aren't allowed, with the script's reason. It records in the audit log each branch created after its repository, and notifies your service of each push.

## See also

- [Command hook](../reference/lore-server-config.md#command-hook) — every setting, placeholder and result of the hook, and its metrics.
- [Hook system config](../reference/lore-server-config.md#hook-system-config) — the hook points, and how pre-handlers and post-handlers run.
- [Deploy a local Lore Server](deploy-local-lore-server.md) — set up the server and its config directory.
