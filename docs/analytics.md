# Product analytics

Turbobook sends product usage events only after you enable analytics. Use **Settings → Privacy** in the Mac app or these commands. The open Privacy tab checks for changes from the CLI once per second.

```sh
turbobook analytics status
turbobook analytics enable
turbobook analytics disable
```

Enable analytics before you open a session. A session that starts with analytics disabled stays disabled. If you disable analytics, a running session stops sending queued events when it checks consent before its next request. A request that is already in progress can complete.

The `enabled` status field shows saved consent. The `available` field shows whether the build has a valid PostHog project token and region. The `do_not_track` field shows whether the current process has `DO_NOT_TRACK=1`. The `active` field is true when all three checks permit analytics for a new session. Set `DO_NOT_TRACK=1` in the environment that starts the session daemon to prevent analytics in that daemon.

## What the two counts mean

| Event | When it counts |
| --- | --- |
| `turbobook_session_started` | A notebook session starts. More clients can join the same session without increasing this count. |
| `turbobook_cell_succeeded` | A notebook cell finishes successfully. Each successful repeat counts. Failed runs, canceled runs, Explore experiments and copies made with Add cells are excluded. Temporary Python processes and containers do not start notebook sessions. |

Each session gets a new random ID. The process holds it in memory and sends it as the PostHog event identifier for that session (`distinct_id`). Clients that share a session use the same ID. The counts cannot show the number of people or identify repeat visitors.

Each event includes a timestamp, the product name (`product=turbobook`), the app version (`app_version`), and a flag that identifies debug builds (`is_debug_build`). Turbobook excludes notebook content, output, paths, client and actor names, credentials and account details.

The request disables person profiles and IP-based location lookup. It sets the event IP address to `0.0.0.0`. PostHog receives the network address of the connection. Privacy and access settings apply to the whole PostHog project. [PostHog data storage settings](https://posthog.com/docs/privacy/data-storage#discarding-ip-addresses-at-project-level)

A background thread sends batches of up to 100 events. Events can be lost when the queue fills, when delivery fails or when the process stops. The counts cover only users who opt in and whose events arrive.

## Release configuration

Release builds read the public project token from `TURBOBOOK_POSTHOG_KEY` and the region from `TURBOBOOK_POSTHOG_HOST` at compile time. The host must be `https://us.i.posthog.com` or `https://eu.i.posthog.com`. If either value is missing or invalid, the build cannot send analytics. Requests use the [PostHog batch capture endpoint](https://posthog.com/docs/api/capture#batch-events).

In a shared project, filter each series by its event name, `product = turbobook` and `is_debug_build = false`. Use total event counts for both series. Apply the same product convention to other apps with a unique product name for each. Existing events from other apps keep their original properties.
