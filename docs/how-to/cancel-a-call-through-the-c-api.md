# Cancel a call through the C API

When you embed the Lore library through the C API, you can stop a call you started and go on making calls in the same process. Calls you can stop include a sync, a clone, and a batch of storage writes. You pass a [cancel token](../glossary.md#cancel-token) to the calls it should stop, and cancel it.

## Before you start

- A program that makes calls through the C API header, `lore.h`, and handles their events in a callback

## Steps

1. **Check how the function takes a cancel.**

    Read the function's reference in `lore.h`. Its note on cancellation is one of these:

    - A note that says where a cancel stops the call means the function takes a cancel. The note also says what a stopped call leaves on disk and on the remote, and what bounds the time from the cancel to `LORE_EVENT_COMPLETE`. It can limit this to some calls: a sync on a [virtual instance](../glossary.md#virtual-instance), for example, doesn't take a cancel yet.
    - `This call does not take a cancel.` means the call runs to its end whatever its token says, even when the token was canceled before the call started.
    - `This call does not take a cancel yet.` means the call completes at once as canceled when its token was canceled before the call started. Otherwise it runs to its end and reports its own status.

    A call can run in the Lore [service process](../glossary.md#service-process) instead of yours, for example once `lore_service_set_use_automatically` has turned the service on for your user. A call relayed to the service runs to its end once relayed: you can only stop it by canceling its token before it starts.

2. **Create a token.**

    ```c
    lore_cancel_token_t token = lore_cancel_token_create();
    if (token == 0) {
        /* No token: a call you start now can't be canceled. */
    }
    ```

    Zero is never a token. `lore_cancel_token_create` returns zero once `lore_shutdown` has ended the library, or when the library can create no more tokens. Only `lore_shutdown` cancels a call that carries zero.

3. **Set the token in the global arguments of each call it should stop.**

    Zero every byte of each structure you pass, padding included, then set the fields the call uses. One token can serve several calls, such as every call of one job.

    ```c
    lore_global_args_t globals;
    memset(&globals, 0, sizeof globals);
    /* Set the fields the call uses, such as repository_path. */
    globals.cancel_token = token;

    lore_revision_sync_args_t args;
    memset(&args, 0, sizeof args);

    lore_event_callback_config_t callback;
    memset(&callback, 0, sizeof callback);
    callback.user_context = (uint64_t)(uintptr_t)job;
    callback.func = on_event;
    lore_revision_sync_async(&globals, &args, callback);
    ```

    Here `job` points to your own state for the call. You can free `globals` and `args` once the function returns.

4. **Cancel the token.**

    ```c
    lore_cancel(token);
    ```

    Call it from any thread, or from inside the call's event callback, as often as you need. It returns at once. While a synchronous call blocks the thread that made it, cancel from another thread. Don't call `lore_cancel` from a signal handler, where it isn't safe: have the handler hand the request to one of your threads.

    Each running call that carries the token and takes a cancel stops at a point where stopping is safe.

5. **Wait for `LORE_EVENT_END`, and read the status.**

    Every call delivers `LORE_EVENT_COMPLETE`, then `LORE_EVENT_END`, exactly once each. Keep handling events until `LORE_EVENT_END`.

    ```c
    static void on_event(const lore_event_t *event, uint64_t user_context)
    {
        struct job *job = (struct job *)(uintptr_t)user_context;
        if (event->tag == LORE_EVENT_COMPLETE) {
            job->status = event->complete.status;
        } else if (event->tag == LORE_EVENT_END) {
            /* The call is over: wake the thread that waits for it. */
        }
    }
    ```

    The status tells you how the call ended:

    - `LORE_ERROR_CODE_CANCELLED` means the call stopped before its end.
    - `0` means the call ran to its end and succeeded. A canceled call does so when it finishes before the cancel reaches it, when it's past the point where it can stop, or when it doesn't take a cancel.
    - Any other code is a failure. Some calls report a failure they met even when the cancel stopped them, such as `lore_repository_gc` and `lore_revision_tree_add`. Their reference says when.

    A synchronous call returns the same status.

    From `LORE_EVENT_COMPLETE`, you can free or reuse a buffer you lent the call: a `lore_bytes_t` the library reads or a `lore_bytes_mut_t` it writes. The callback and its `user_context` stay in use until `LORE_EVENT_END`. For a notification subscription, `LORE_EVENT_COMPLETE` means the subscription is in place, and the subscription runs on until you cancel its token or unsubscribe: `LORE_EVENT_END` then follows. A subscription relayed to the service process ends only when you unsubscribe. Where one to the repository was already in place, the call changes nothing and ends at once, and its token doesn't end that subscription.

    A canceled call doesn't undo the work it did. Its reference says what it leaves, such as a working tree between two revisions after a sync, or an instance that holds only some of its files after a clone.

6. **In the same callback, read which items of a batch call ran.**

    A batch call reports each item in an event of its own. A cancel stops `lore_storage_put`, for example, before the next item it would start. The items it started run to their end and report their own results, and each item it didn't start reports `LORE_ERROR_CODE_CANCELLED`:

    ```c
    if (event->tag == LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE) {
        const lore_storage_put_item_complete_event_data_t *item =
            &event->storage_put_item_complete;
        if (item->error.error_code == LORE_ERROR_CODE_CANCELLED) {
            /* The item with this item->id didn't start. */
        }
    }
    ```

    A call whose token was canceled before it started sends no per-item events. Each batch call's reference says how its items report a cancel.

7. **Destroy the token once no call needs it.**

    ```c
    lore_cancel_token_destroy(token);
    ```

    Calls that still carry the token run on, and you can no longer cancel them with it. To stop them, cancel the token before you destroy it. Don't cancel or pass a token after you destroy it: the library can hand out the same handle again. A canceled token stays canceled, so create a new token for the next job.

8. **Shut the library down when you're done with it.**

    Call `lore_shutdown` from outside any event callback once you'll make no further calls, and keep handling the events of calls still running while it waits. It refuses new calls from the moment it starts. It then cancels every call still running, whether or not the call carries a token, and ends every notification subscription in your process. It waits up to 10 seconds for every call to end. A call that doesn't take a cancel, or doesn't take one yet, runs to its end meanwhile. So does a call relayed to the service process.

    Before you call it, take down any notification subscription that runs in the service process. Shutdown can't end such a subscription, and once it has started it refuses the unsubscribe too:

    1. Wait for the subscribe call to deliver `LORE_EVENT_COMPLETE`. An unsubscribe made before then finds no subscription to end.
    2. If the subscribe call succeeded, call `lore_notification_unsubscribe`, and check its status. If it failed and the subscribe call hasn't delivered `LORE_EVENT_END`, call it again.
    3. Wait for the subscribe call's `LORE_EVENT_END`.

    ```c
    int32_t result = lore_shutdown();
    while (result == LORE_ERROR_CODE_CALLS_STILL_RUNNING) {
        result = lore_shutdown();
    }
    ```

    Handle each value it returns:

    - `0`: Every call has ended. The library no longer uses any memory or callback you passed it, and every token is destroyed.
    - `LORE_ERROR_CODE_CALLS_STILL_RUNNING`: A call was still running after 10 seconds, and the library hasn't shut down. Each call still running goes on using its memory and callback until it delivers `LORE_EVENT_END`, so keep handling its events. New calls are still refused. Call `lore_shutdown` again to wait again.
    - `LORE_ERROR_CODE_SHUT_DOWN_IN_CALLBACK`: You called it from inside an event callback. Nothing changed.
    - `LORE_ERROR_CODE_SHUT_DOWN`: The library has already ended.

    Once the library has ended, `lore_cancel` does nothing.

## Result

Each call you canceled delivers `LORE_EVENT_END`. One that stopped before its end reports `LORE_ERROR_CODE_CANCELLED`, or a failure its reference names.

## See also

- [Cancellation](../explanation/system-design.md#68-cancellation) in the system design — how a canceled call stops and what it leaves.
- [ADR-00058](../developing/decisions/00058-client-calls-stop-cooperatively-and-leave-what-a-crash-leaves.md) — why a canceled call stops cooperatively and leaves what ending the process at that point leaves.
