//! Link state from systemd-networkd (`org.freedesktop.network1`).
//!
//! Polls the Manager's `ListLinks` (and each link's `Describe` and
//! `OperationalState`) once at start-up and then every 5 s (`listen`), so a
//! change, a newly-appeared link (hot-plug) included, never stalls longer
//! than 5 s. networkd exports no D-Bus signal to wait for instead (#1724).
//!
//! All D-Bus I/O goes through [`hytte_bus::call`] and [`hytte_bus::signals`]
//! so the shared connection supervisor handles reconnects automatically.
//!
//! # Backend selection (issue #80)
//!
//! systemd-networkd is **not** the link manager on every host — a
//! `NetworkManager`-managed desktop runs no networkd at all, so `ListLinks`
//! errors with `ServiceUnknown` and the panel's "All links" list stays empty.
//! At startup we probe (via [`crate::wifi_backend::probe_backend`]-style
//! `ListNames`/`ListActivatableNames`) whether networkd is actually present and
//! manages a link; if it isn't and **`NetworkManager` is**, the link list is
//! sourced from NM over D-Bus instead (see `crate::networkd_nm`), feeding the
//! *same* [`Link`] list the panel already renders. This mirrors the #96 Wi-Fi
//! `NetworkManager` backend. No `/sys` scraping (rejected on #80/#91).
//!
//! # Listing a link is not managing it (issue #1688)
//!
//! networkd's `ListLinks` lists **every** kernel link, `lo` and the links
//! another manager configures included, so "networkd answers with links"
//! holds for any networkd that is running, including one that manages
//! nothing on a `NetworkManager` box. What says whether a link is
//! networkd's is its `AdministrativeState` in the link's `Describe` JSON
//! (the private `AdministrativeState`). networkd counts as managing the
//! host's network when at least one link it lists is its own
//! (`networkd_manages`), and that one function is the test both the
//! start-up probe and the mid-session switch below apply, so the two
//! cannot disagree about the same reading.
//!
//! A link networkd configures **only with a `.network` file systemd itself
//! ships** is not its own in that sense. systemd installs files such as
//! `80-container-ve.network` (`[Match] Kind=veth Name=ve-*`), which
//! configure the host side of a container's link whoever made it. So on a
//! `NetworkManager` box that runs a `NixOS` container with
//! `privateNetwork = true` and a host address, and a networkd, networkd has
//! the `ve-<name>` link `configured`. That is not evidence that networkd
//! runs the host's network. A link counts only when its `.network` file or
//! one of its drop-ins is an operator's (`NetworkFile`), and a copy of the
//! same file in `/etc` or `/run` is an operator's. That also leaves out a
//! `failed` link with no `.network` file at all: every networkd that has
//! `Describe` names the file of a link that has one, so such a link is one
//! networkd failed before it looked for a file.
//!
//! A link whose state could not be read (its `Describe` failed) is not a
//! "no" either. It is undecided, as a `pending` link is, and the
//! mid-session watch reads networkd again for it.
//!
//! Two start-up cases still pick a networkd that manages nothing: no
//! `NetworkManager` runs, or its probe is inconclusive (#607), and networkd
//! answers. Then nothing says `NetworkManager` is there, networkd answered,
//! and its `listen` loop re-polls, so the probe keeps networkd
//! (`backend_without_a_managing_networkd`). A `NetworkManager` that starts
//! later takes the list from such a networkd (below).
//!
//! # "Nothing to ask" is not "nothing there" (issue #608)
//!
//! Because the link list can be sourced from a daemon that isn't running, the
//! *absence* of a reading needs a representation of its own — otherwise every
//! consumer reads "no primary link" as "offline" and "no links" as "no
//! interfaces", which on a host with neither daemon is a negative claim built
//! out of a question nobody answered. [`LinkSource`] carries that distinction
//! alongside [`links`]/[`primary`], which keep their existing types.
//!
//! # A transient startup failure is not an absent daemon (issue #621)
//!
//! Once the probe has elected `LinkBackend::Networkd`, a first `refresh` that
//! fails cannot mean "networkd isn't here" — the probe just established that it
//! is. It means the bus hiccuped in the microseconds since. That failure is
//! therefore retried, unboundedly and audibly, rather than ending the task:
//! see `STARTUP_REFRESH_RETRY`.
//!
//! # A networkd that starts after the shell (issue #1680)
//!
//! The probe is made once, at start-up, and since #1652 it never starts a
//! networkd that is not running. So a networkd that is stopped when the
//! shell starts, or caught in its own restart gap (a `nixos-rebuild switch`
//! at login), leaves the session on `NetworkManager` or on no source at all.
//! While the backend is one of those two, the service therefore watches
//! `NameOwnerChanged` for `org.freedesktop.network1` and reads networkd's
//! links again whenever that name gains an owner, after a hole in the
//! subscription (`until_networkd_takes_over`), and, while the
//! subscription's rule is not in, every 10 s for a networkd that was not
//! running, since no owner change reaches it then (#1710, below). Every read
//! is sent `no_auto_start()`, so the watch starts nothing.
//!
//! **When it switches.** It switches when that reading passes the start-up
//! probe's own test for the backend it would replace. From
//! `NetworkManager` that test is the conservative one: networkd must manage
//! at least one of the links it lists (#1688). A networkd that manages none
//! of them, fails to answer, or is gone again leaves a working
//! `NetworkManager` source alone, so `systemctl start systemd-networkd` on a
//! `NetworkManager` box with no `.network` files keeps the panel on
//! `NetworkManager`. A reading that has a link networkd has not decided
//! about yet (`pending`: udev has not processed it), or one whose state
//! could not be read, and none that networkd manages, is read again after a
//! re-check interval: a networkd that has just started lists its links
//! before it has looked at them. The interval is 10 s for the first three
//! such readings in a row and 60 s after that, so a link that stays
//! undecided costs one read a minute; any other answer from networkd, or a
//! sign from the bus, starts it at 10 s again. A read that a running
//! networkd failed to answer is read again after 10 s every time, however
//! many came before it. From no source at all any answer from networkd will
//! do, since the start-up probe picks networkd then too when
//! `NetworkManager` is absent, and the session has no reading to lose.
//!
//! **What a switch publishes.** The `NetworkManager` watcher is stopped
//! first: it is dropped, mid-call or not, before networkd's reading is
//! published, so none of its writes can land after the switch. Then the
//! networkd reading that decided the switch replaces the link list, the
//! primary link and the [`LinkSource`] at once, with nothing awaited in
//! between, in the order every refresh writes them. So the panel never
//! sees an empty list, never sees the list of one source labelled with the
//! other's name for longer than those three writes take, and never sees a
//! list that mixes both. From then on the service runs networkd's own
//! `listen` loop, as if the probe had picked networkd, until networkd stops,
//! or a `NetworkManager` starts while networkd manages nothing (below).
//!
//! **A networkd that starts managing a link while it runs (issue #1722).**
//! A networkd that is already running and starts managing a link later (a
//! `.network` file added, then `networkctl reload`) does not change hands,
//! so no owner change says so. While `NetworkManager` is the source and
//! networkd answers managing nothing, the watch therefore reads networkd
//! again every `NETWORKD_IDLE_RECHECK` (60 s), through the same read and the
//! same test as every other reading here, so such a networkd takes the list
//! within a minute of the reload. Until #1722 it was taken over only at its
//! next owner change or hole. That re-read is for an answering networkd
//! alone: a networkd that is not running is waited for on the bus, as
//! before, and one that loses its name while the re-read is pending cancels
//! it. A watch for networkd's own `PropertiesChanged` on each link's
//! `AdministrativeState` would see the reload at once, but `hytte-bus`
//! subscribes one object path at a time and networkd's links come and go,
//! so the watch reads on a timer instead (see `NETWORKD_IDLE_RECHECK`). The
//! other way round, while networkd is the source, it is `listen`'s own 5 s
//! poll that sees networkd stop managing its links (#1724, #1726, below).
//!
//! # A networkd that stops mid-session (issue #1688)
//!
//! While networkd is the source, a networkd that stops leaves its last links
//! in the panel, marked unanswered: its `listen` loop reads it every 5 s,
//! starts nothing, and retracts the [`LinkSource`] on the first read that
//! finds it gone. On a host that also runs `NetworkManager`, that used to
//! last until the shell restarted. So beside that loop the service watches
//! networkd's name too (`until_networkd_stops`), and when networkd has had
//! no owner for `NETWORKD_STOP_GRACE` (10 s) it reads `NetworkManager`'s
//! links, sent `no_auto_start()` like every read here. If `NetworkManager`
//! answers, the link list moves to it. That is what the start-up probe picks
//! on a host where networkd is stopped and `NetworkManager` runs, so a
//! restarted shell and a running one agree.
//!
//! **Not on a restart.** A networkd that gets its name back within the grace
//! period, and manages a link, is kept, and `NetworkManager` is not even
//! read: restarting networkd, by hand, by systemd after a crash or by
//! `nixos-rebuild switch`, leaves the name unowned for well under a second
//! (`NETWORKD_STOP_GRACE`), and moving the panel to `NetworkManager` and
//! back for that would be a bounce with nothing behind it. A networkd that
//! gets its name back, then or later, is read first, as for a
//! `NetworkManager` that starts (below), since it is a networkd nobody has
//! read: one that comes back managing nothing hands the list to a
//! `NetworkManager` that answers. Until the #1718 review it was the source
//! again unread, so a `NetworkManager` that started inside networkd's
//! restart gap (a `nixos-rebuild switch` that enables `NetworkManager` and
//! restarts networkd) left the list on a networkd that manages nothing. A
//! hole in the watch's subscription reads networkd the same way, wherever
//! the watch is, since networkd may have come back inside it; until the
//! review's re-review a hole while networkd was away only asked for its
//! owner, and such a networkd was the source again unread.
//!
//! **Without `NetworkManager`.** If `NetworkManager` is not running, the
//! panel stays as it was before #1688: networkd's last links, marked
//! unanswered. The watch then waits for either daemon to take its name, with
//! no timer while its rule is in (on a bus without it, below). networkd
//! coming back is read, as above, and is the source
//! again; a `NetworkManager` that starts while networkd is still away is
//! read then, and takes the list. A `NetworkManager` that is running but fails to
//! answer is read again 10 s later. One that leaves in the middle of the
//! read, after answering `GetDevices`, fails the whole read the way
//! networkd's own reader does (`ends_the_read`), so it counts as not
//! running (or, gone with a call in flight, as failing to answer), never as
//! one with no links (#1713 review).
//!
//! **What the switch publishes.** The same as the switch to networkd, in the
//! other direction. networkd's `listen` loop is dropped first, mid-call or
//! not. Then the [`LinkSource`] is retracted to [`LinkSource::Unknown`] (a
//! networkd gone for 10 s is not answering, and the loop has usually said
//! so already), and the `NetworkManager` reading that decided the switch
//! replaces the link list, the primary link and the source, with nothing
//! awaited in between. So no handle ever holds an empty list or one mixing
//! both, and the source handle never names one source while the list handle
//! holds the other's. (A reader that combines the two handles can still
//! pair them out of step for one poll: see `fall_back`.) From then on the
//! service is where the probe's `NetworkManager` verdict puts it: the
//! `NetworkManager` watcher runs, and a networkd that comes back and manages
//! a link takes over again (above).
//!
//! **On a bus that refuses the watch's rule.** Both watches wait at most
//! 10 s for the bus to install their `NameOwnerChanged` rule, then read
//! without it, and a rule that lands later is a hole. While networkd runs
//! and the rule is not in, the stop watch asks the bus for networkd's owner
//! every 10 s, so a networkd that stops is still replaced (#1713 review).
//! Since #1710 a rule that was in and is lost on a reconnect the bus refuses
//! on the new connection is the same case: `hytte-bus` says when a rule goes
//! (`SignalSubscription::unsubscribed`), and the watch then asks on that
//! timer until the rule is back, where until #1710 it went on counting the
//! rule as in and a networkd that stopped after the loss was not seen for
//! the session. The loss itself asks nothing, since on an ordinary
//! reconnect the rule is back within the first 10 s, behind the
//! `Resubscribed` marker that reads networkd anyway.
//!
//! Without the rule, networkd coming back is no more visible than its loss.
//! So the end of a grace period, which reads `NetworkManager`, first asks
//! whether networkd has its name back, and reads networkd if it has: a
//! question on the timer that caught a restart in its sub-second gap would
//! otherwise hand the list to `NetworkManager`, for the takeover watch to
//! hand it back (the #1738 review, LOW-2). The same goes for the re-read
//! of a `NetworkManager` that failed to answer. And with neither daemon
//! running, the watch asks the bus every 10 s for networkd's owner, then
//! for `NetworkManager`'s, and reads the one that is back (networkd first),
//! and a verdict from `listen`'s poll, which only a networkd that is back
//! and answering sends, moves it as it moves a running one (the #1738
//! review, LOW-1). Until then that step followed nothing while the rule was
//! out, so a lost rule left the list on networkd's last links until the rule
//! was back, where before #1710, when a lost rule still read as in, the
//! watch never saw networkd stop and that verdict handed the list over.
//!
//! # A `NetworkManager` that starts beside a networkd that manages nothing (issue #1688)
//!
//! With no `NetworkManager` at start-up, the probe keeps a networkd that
//! answers but manages none of its links, so that its `listen` loop picks
//! the links up as they enrol. Once a `NetworkManager` runs, that networkd is
//! no longer the source the probe's own rule would pick: networkd is
//! preferred only when it manages a link (#1690). So the stop watch also
//! follows `NetworkManager` taking its name. When it does while networkd has
//! its own, the watch reads networkd's links (sent `no_auto_start()`, like
//! every read here) and applies `networkd_manages`, the test the probe and
//! the takeover watch apply:
//!
//! - **A link networkd manages:** networkd stays the source, and the watch
//!   goes back to waiting.
//! - **None, and none undecided:** the watch reads `NetworkManager`, and if
//!   it answers, the link list moves to it, published as for a networkd that
//!   stopped (above): networkd's loop dropped, the source retracted, then
//!   `NetworkManager`'s reading.
//! - **None, but a link undecided** (`pending`, or its `Describe` failed):
//!   the watch does not switch yet. It reads networkd again 10 s apart, as
//!   the takeover watch does for its first three undecided readings
//!   (`recheck_after`); 10 s after a read that failed, without counting it;
//!   and at once on a sign from the bus. An undecided link may be one
//!   networkd is about to configure (a networkd that has just started lists
//!   its links `pending` until udev answers, in well under a second), so
//!   moving the list on the first such reading would take it from a source
//!   that is answering, only for the takeover watch to move it back on its
//!   first decided reading.
//! - **Still undecided after three re-reads** (30 s on): read as none
//!   managed, so the watch reads `NetworkManager` (#1718 review). A link
//!   that is undecided that long stays so: a systemd older than 249 has no
//!   `Describe` and leaves every link unread, and a link can stick
//!   `pending`. The start-up probe picks `NetworkManager` on such a host,
//!   and before the review the watch read such a networkd a minute apart for
//!   the session instead. This cannot flap: the takeover watch takes the list
//!   back only on a decided reading in which networkd manages a link.
//!
//! networkd losing its name meanwhile is a stop (above), and
//! `NetworkManager` losing its own ends the check, leaving networkd the
//! source (#1718 review). A `NetworkManager` that is not running by the time
//! it is read leaves networkd the source until it takes its name again; one
//! that fails to answer is read again, after networkd, 10 s later.
//!
//! After the switch the takeover watch runs, as after any switch to
//! `NetworkManager`. Its first reading finds the same networkd managing
//! nothing, so the list stays; a networkd that comes to manage a link takes
//! it over again by the takeover rule (above).
//!
//! The watch acts on `NetworkManager` *taking* its name, and also reads
//! networkd as a check does when it starts and after a hole (#1718 review
//! and its re-review). So a `NetworkManager` that took its name before the
//! watch's rule was in place, that was already running when an inconclusive
//! probe kept networkd, or that started inside a hole in the subscription is
//! read too. One that starts while the stop watch's rule is not in (on a bus
//! that refuses it, or since a reconnect cost it) reaches the watch no more
//! than networkd's own loss does, so it is seen at the watch's next
//! question on its timer, which while the poll's last verdict is that
//! networkd manages no link goes on to the question a verdict asks, and to
//! its check (#1710). Until #1710 that timer asked only for networkd's
//! owner, and such a `NetworkManager` was not seen until networkd stopped or
//! the poll's verdict next changed (#1726).
//! A `NetworkManager` that has the list and gives its name up inside a hole
//! in the takeover watch's subscription is asked about at the hole (below).
//!
//! # A networkd that stops managing its links while it runs (issues #1724, #1726)
//!
//! The mirror of #1722. A networkd that is the source because it manages a
//! link can stop managing it without changing hands: the device an
//! operator's `.network` file matched is unplugged (a USB tether), or the
//! file is removed and `networkctl reload` run. Nothing on the bus says so,
//! and a `NetworkManager` that runs beside it took its name long ago, so
//! until #1724 the list stayed on a networkd that manages nothing, which a
//! fresh shell's probe would not pick, until either daemon restarted. #1722
//! made that reachable by any matched hot-plug: the takeover watch's idle
//! re-read moves the list to networkd within a minute of the device
//! appearing.
//!
//! What sees it is `listen`'s own poll, which reads networkd's links every
//! 5 s while networkd is the source. Each reading it publishes is judged by
//! `networkd_manages`, and that verdict goes to the stop watch on a
//! `tokio::sync::watch` channel, sent only when it changes (`send_verdict`,
//! #1726). A change to `No` or to `NotYet` (no link networkd manages, and
//! one it has not decided about), from `Yes` or from each other, takes the
//! stop watch from waiting (`Fallback::Running`) to the check a
//! `NetworkManager` start makes (above), and that check makes every
//! switching decision: a link networkd manages keeps it the source; none,
//! and none undecided, reads `NetworkManager`, which takes the list if it
//! answers; an undecided one is read again on the check's back-off and read
//! as none managed after its fast re-reads (#1718 review), so the check
//! never switches on an undecided reading, and a networkd whose reading
//! goes from a managed link to undecided for good hands the list over about
//! 30 s after the verdict. So the list moves within one poll, 5 s, of
//! networkd letting its link go, and the stop watch reads networkd only
//! when the poll has found it managing no link. Under #1724 the stop watch
//! read networkd's links again a minute after its last read, beside the
//! poll's reads of the same every 5 s.
//!
//! Before it checks, the stop watch asks the bus whether `NetworkManager`'s
//! name has an owner, once per such change and awaited alone (#1657). With
//! no owner there is nothing to hand the list to, so nothing is read: on a
//! host without `NetworkManager`, where the start-up probe keeps a networkd
//! that manages nothing, the verdict costs that one question. The bus
//! answers it itself, so it starts nothing. An answer the bus cannot give
//! goes on to the check, the direction that cannot leave #1724 in place:
//! its read of `NetworkManager` finds one that is not running, and networkd
//! stays the source.
//!
//! Each change moves the watch once, a change between `NotYet` and `No`
//! included (the orchestrator's decision on #1727): a check that kept
//! networkd on a managed link the poll never saw, let go again before the
//! next poll, is followed by another check when that poll goes from
//! `NotYet` to `No`, and that one hands the list over. The check makes
//! every switching decision, so a check that finds nothing new costs one
//! question and one read and moves nothing. What no change reaches is
//! narrower: such a link between two polls whose verdicts are the same (for
//! one, `NotYet` or `No` on both sides, with the link managed only between
//! them) sends nothing, and keeps the list beside a running
//! `NetworkManager` until the verdict next changes, either daemon restarts,
//! or the subscription has a hole. A verdict that holds still wakes
//! nothing, a read that failed sends nothing, and a verdict the poll has
//! taken back to `Yes` by the time the watch looks is not seen (the channel
//! holds the latest). The channel starts at `Manages::Yes`, which claims
//! nothing: the stop watch's own first read decides start-up, and on a
//! host without `NetworkManager` whose networkd manages no link the poll's
//! first verdict is the one question.
//!
//! A reading that holds still cannot flap: the takeover watch that runs
//! after the switch takes the list back only on a decided reading in which
//! networkd manages a link. A reading that toggles can move the list both
//! ways (#1725 review): a device an operator's `.network` file matches that
//! comes and goes, such as a flaky USB tether, is handed to
//! `NetworkManager` within a poll of going and taken back by the takeover
//! watch's idle re-read (#1722) once it is there again, where before #1724
//! a networkd that took the list kept it. The takeover watch bounds the
//! rate: it reads networkd at once after a switch, finding what the switch
//! was made on, and then not for a minute, so each stay on `NetworkManager`
//! lasts a minute, and the list moves each way at most once a minute. A stay
//! on networkd is no longer bounded below: a device that is back and goes
//! again moves the list to `NetworkManager` within a poll, where #1724's
//! re-read waited a minute for that too, so a device that keeps toggling
//! can move the list twice a minute rather than once. Only a device that
//! toggles back in the moment between the read that moved the list and the
//! takeover watch's first read moves it straight back. `n21` in `real_bus`
//! pins both. Each switch republishes the list from the other backend and
//! says so in the journal.
//!
//! # A `NetworkManager` that stops while it has the list (issue #1688)
//!
//! While `NetworkManager` is the source, the takeover watch also follows
//! `NetworkManager`'s own name. If it loses it and has not taken it back
//! `NETWORKD_STOP_GRACE` (10 s) later, networkd is read again, and any
//! answer takes the list: the takeover rule from no source, since there is
//! no `NetworkManager` left to keep the list for, and with `NetworkManager`
//! absent the start-up probe keeps an answering networkd too. So a
//! `NetworkManager` that took the list from a networkd managing nothing and
//! then stopped for good gives it back, where until the #1718 review its
//! last links stayed, marked unanswered, beside a networkd that still
//! answered. A networkd that is not running then is taken on its next
//! answer, when it gains an owner.
//!
//! A `NetworkManager` back within the grace period is a restart: nothing is
//! read, and the list does not move to networkd and back. One back after
//! the grace period puts the rule back to "a link networkd manages" for
//! every reading after that, including one in flight when it comes back:
//! networkd's read at the end of the grace period races the subscription
//! (#1718 re-review), so only a `NetworkManager` back after networkd has
//! answered, and before the watch has judged that answer, still costs one
//! round trip to networkd and back. Nothing is started: networkd's read is the
//! same `no_auto_start()` read as every other.
//!
//! A loss before the takeover watch's rule is in place reaches nobody, so
//! once the rule is in, the watch asks the bus whether `NetworkManager`'s
//! name has an owner, and no owner starts the grace period there (#1718
//! re-review). That covers a `NetworkManager` that answered the read that
//! took the list and left at once (in the stop watch's race between that
//! read and the loss, the answer can win), one that left between the switch
//! and the rule, and the probe's `NetworkManager` verdict on an inconclusive
//! probe (#607), which may name a `NetworkManager` that is not running. On
//! a bus that refuses the rule the question is asked at the rule's
//! deadline.
//!
//! A loss inside a hole in the subscription reaches nobody either. So a
//! hole, and the rule landing late (a hole too), asks the same question
//! before networkd is read, and no owner starts the grace period there too
//! (#1724; at the hole since the #1725 review). Such a loss is seen at the
//! hole, whatever networkd is doing, for one call per hole.
//!
//! While the rule is not in, no hole comes, and no loss or return either:
//! on a bus that refuses the rule, and since #1710 also once a reconnect of
//! the shell's own connection has cost a rule that was in and the bus
//! refuses it on the new connection (`hytte-bus` says when a rule goes). The
//! takeover watch then asks the question every 10 s, and before every read
//! of networkd, the one at the end of a grace period included, so a loss is
//! seen within 10 s, and a return inside the grace period is seen at its
//! end (the #1738 review, LOW-2). A networkd that was not running is read
//! every 10 s, so one that starts is read within 10 s. A reading with a
//! timer of its own keeps it: an idle networkd is read a minute apart and an
//! undecided one on its back-off, as with the rule (the #1738 review,
//! LOW-3; #1710 as first built read every reading every 10 s, which for a
//! running networkd is a `Describe` and a `Get` per link each time). Until
//! #1710 the idle re-read (#1722) asked instead, a minute apart and only
//! beside an idle networkd; a networkd that was not running was not read
//! again at all; and a rule lost on a reconnect still counted as in, so a
//! loss after it was not seen for the session (the #1725 re-check). The
//! loss of the rule itself asks nothing: on an ordinary reconnect the rule
//! is back within the first 10 s, behind the marker, which asks.
//!
//! A question the bus leaves unanswered (its deadline missed with the
//! connection alive, so no second marker follows) says nothing either way.
//! Since #1710 every read after it asks again first, whatever wakes the
//! watch (networkd's own owner change and the end of a grace period since
//! the #1738 review, NIT-1), until a question is answered; until then the
//! error read as `NetworkManager` holding its name, and with the rule in
//! nothing asked again, so a loss it hid was not seen for the session (the
//! #1725 re-check).
//!
//! Since #1710 the question is asked wherever the watch is. An owner means
//! `NetworkManager` holds its name, as an owner change would have said: one
//! back inside a hole, during its grace period or after it, keeps the list.
//! Until #1710 a hole asked only while the watch took `NetworkManager` to
//! hold its name, so such a one was taken to be gone: networkd took the
//! list on its next answer, and, if it manages nothing, gave it back at the
//! stop watch's first read. No owner starts the grace period only from
//! there: a grace period that runs still runs from the loss the watch saw.
//!
//! One case is left in which an unanswered question is not asked again at
//! once: one that goes unanswered (a hole's, or the one the watch asks when
//! it starts) while networkd is not running and the rule is in. No read is
//! due then, so nothing asks again until networkd takes its name, whose
//! owner change asks before networkd is read (the #1738 review, NIT-1:
//! until then that read was judged by the rule the watch had, so a
//! `NetworkManager` back unseen lost the list to an idle networkd, and got
//! it back at the stop watch's first read), or the subscription has another
//! hole. A loss is seen late, and a return missed, only meanwhile, while
//! there is no networkd to hand the list to.

use anyhow::{Context, Result};
use futures_signals::signal::{Mutable, Signal};
use futures_util::{Stream, StreamExt};
use hytte_bus::{BusKind, SignalItem, call, signals};
use hytte_reactive::{Service, registry, shared, spawn_supervised};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use crate::handshake::{Handshake, RuleWatch, subscribe_then_snapshot};
use crate::retry;
use crate::wifi_backend::BackendChoice;

const NETWORKD_NAME: &str = "org.freedesktop.network1";
const MANAGER_PATH: &str = "/org/freedesktop/network1";
const MANAGER_IFACE: &str = "org.freedesktop.network1.Manager";
const LINK_IFACE: &str = "org.freedesktop.network1.Link";

pub struct NetworkdService;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OperationalState {
    #[default]
    Missing,
    Off,
    NoCarrier,
    Dormant,
    DegradedCarrier,
    Carrier,
    Degraded,
    EnslavedRouting,
    Routable,
    Unknown,
}

impl OperationalState {
    fn parse(s: &str) -> Self {
        match s {
            "missing" => Self::Missing,
            "off" => Self::Off,
            "no-carrier" => Self::NoCarrier,
            "dormant" => Self::Dormant,
            "degraded-carrier" => Self::DegradedCarrier,
            "carrier" => Self::Carrier,
            "degraded" => Self::Degraded,
            "enslaved" => Self::EnslavedRouting,
            "routable" => Self::Routable,
            _ => Self::Unknown,
        }
    }

    /// Coarse priority used to pick a "primary" link (highest wins).
    pub(crate) fn priority(self) -> u8 {
        match self {
            Self::Routable => 5,
            Self::Degraded => 4,
            Self::EnslavedRouting => 3,
            Self::Carrier | Self::DegradedCarrier => 2,
            Self::Dormant => 1,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LinkAddress {
    pub addr: IpAddr,
    pub prefix_len: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Link {
    pub idx: i32,
    pub name: String,
    pub operational: OperationalState,
    pub addresses: Vec<LinkAddress>,
    pub gateway_v4: Option<Ipv4Addr>,
    pub gateway_v6: Option<Ipv6Addr>,
    pub routes: Vec<RouteSummary>,
}

#[derive(Clone, Debug)]
pub struct RouteSummary {
    pub destination: IpAddr,
    pub prefix_len: u8,
    pub gateway: Option<IpAddr>,
    pub family: i32,
}

/// Whether any link manager is actually answering — the difference between
/// *unknown* and *known-absent* (issue #608).
///
/// [`links`] and [`primary`] cannot carry this themselves. An empty link list
/// and a `None` primary each mean two different things: "the manager answered
/// and there is no routable link / no interfaces", and "there is no manager to
/// answer". Only the first deserves the word *Offline*. #607's screenshot is
/// what the conflation looks like — the Connection card reporting "Offline / 0
/// interface(s)" directly above six live interfaces moving traffic, because the
/// traffic card reads the kernel while this service reads D-Bus.
///
/// A **separate signal** rather than a third state on [`primary`], so consumers
/// that only want the link — the bar chip, the address rows — keep their
/// `Option<Link>` untouched and only the callers that render an *absence* have
/// to ask. That is the one difference from `nightlight`'s pending toggle state
/// ([`hytte_reactive::Pending`], #599), which folds its in-flight request into
/// the signal the switch already bound to because there was exactly one
/// consumer; here there are several, and most of them do not care.
///
/// It is also **not** `LinkBackend`. That is the *decision* of which daemon to
/// run a watcher against, and it is deliberately optimistic: an inconclusive
/// probe still picks `NetworkManager` so the watcher can self-heal (#607). This
/// is the *observation*, and it only names a source once that source has
/// actually produced a reading — so an optimistic guess can never launder itself
/// into a claim about the host.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LinkSource {
    /// Nothing has answered (yet). The startup probe may still be running, or
    /// it may have picked a backend that has produced no reading — including
    /// the optimistic `NetworkManager` fallback of an inconclusive probe, and a
    /// manager that has stopped answering since. An empty [`links`] or a `None`
    /// [`primary`] here means *not asked*, not *not there*.
    #[default]
    Unknown,
    /// systemd-networkd answered; its view of the host is what we render.
    Networkd,
    /// `NetworkManager` answered; ditto.
    NetworkManager,
    /// The bus answered and neither systemd-networkd nor `NetworkManager` is
    /// available: this host has no link manager. A *positive* finding, in the
    /// spirit of [`crate::wifi_backend::BackendChoice::None`] and
    /// [`crate::geoclue::LocationState::Unavailable`] — though note it is a fact
    /// about the *managers*, not about the kernel's interfaces, which may well
    /// be up and routing. It is a fact about the start-up probe's moment: a
    /// systemd-networkd that starts later replaces it with
    /// [`Self::Networkd`] (#1680).
    Unavailable,
}

impl LinkSource {
    /// Whether a link manager is currently answering — i.e. whether an empty
    /// [`links`] or a `None` [`primary`] may be rendered as a statement about
    /// the host ("Offline", "0 interfaces") instead of as "we don't know".
    ///
    /// [`Self::Unavailable`] answers **false**: knowing that nothing manages the
    /// links tells you nothing about whether the host is online, which is
    /// precisely #608's complaint.
    #[must_use]
    pub fn is_answering(self) -> bool {
        matches!(self, Self::Networkd | Self::NetworkManager)
    }
}

#[doc(hidden)]
pub struct NetworkdHandles {
    pub(crate) links: Mutable<Vec<Link>>,
    pub(crate) primary: Mutable<Option<Link>>,
    /// Whether anything is answering for the two above — see [`LinkSource`].
    /// Written by the backend probe and promoted/retracted by every refresh.
    pub(crate) source: Mutable<LinkSource>,
}

impl Default for NetworkdHandles {
    fn default() -> Self {
        Self {
            links: Mutable::new(Vec::new()),
            primary: Mutable::new(None),
            // Nothing has been asked yet, and that is exactly what this says.
            source: Mutable::new(LinkSource::Unknown),
        }
    }
}

/// Which daemon should source the interface/link list on this host.
///
/// Probed once at startup. systemd-networkd is preferred when it is actually
/// managing links (at least one link it lists is its own,
/// [`networkd_manages`], #1688); otherwise, if `NetworkManager` is present, NM
/// provides the list (issue #80). A
/// `NetworkManager` or `None` verdict is revisited when networkd starts later
/// (#1680, [`until_networkd_takes_over`]); a `Networkd` one when networkd
/// stops and `NetworkManager` answers, or `NetworkManager` starts while
/// networkd manages none of its links (#1688, [`until_networkd_stops`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LinkBackend {
    /// systemd-networkd (`org.freedesktop.network1`) is the active manager.
    Networkd,
    /// `NetworkManager` (`org.freedesktop.NetworkManager`) sources the links.
    NetworkManager,
    /// Neither is usable; the link list stays empty (panel shows nothing, as
    /// it does today) until systemd-networkd starts (#1680).
    None,
}

impl LinkBackend {
    /// What is *known* about the link source the moment this verdict is reached,
    /// before any watcher has read anything.
    ///
    /// Only [`LinkBackend::None`] is knowledge — the bus answered and there is
    /// no manager, so [`LinkSource::Unavailable`] can be published immediately.
    /// The two named backends are a *plan*, and one of them is reached by an
    /// explicitly optimistic fallback (#607), so they publish nothing until a
    /// read actually lands: `refresh` is what promotes them to a named
    /// [`LinkSource`].
    fn initial_source(self) -> LinkSource {
        match self {
            Self::None => LinkSource::Unavailable,
            Self::Networkd | Self::NetworkManager => LinkSource::Unknown,
        }
    }
}

// ── Which links networkd manages (#1688) ─────────────────────────────────────
//
// systemd citations are to systemd 262.2, the `systemd` of the nixpkgs this
// flake pins (`a349d4b3`).

/// What networkd is doing with one link: the link's `AdministrativeState`,
/// read from its `Describe` JSON (#1688).
///
/// Not the link's [`OperationalState`], which is the kernel's view and which
/// networkd reports for every link it lists, whoever configures it. networkd
/// writes the key from `link->state` (`src/network/networkd-json.c:1560`), in
/// the words of `link_state_table` (`src/network/networkd-link.c:3152-3160`)
/// for the enum `LinkState` (`src/network/networkd-link.h:14-24`). The same
/// value is the link's `AdministrativeState` D-Bus property
/// (`src/network/networkd-link-bus.c:700`); the `Describe` the read already
/// makes carries it, so reading it costs no call.
///
/// Which states count as networkd managing the link is
/// [`Self::is_managed`]; which say nothing yet is [`Self::is_undecided`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum AdministrativeState {
    /// udev has not processed the link yet, so networkd has not looked for a
    /// `.network` file for it.
    Pending,
    /// networkd is applying a `.network` file to the link. A caller sees this
    /// only for a `failed` link being reconfigured
    /// (`link_reconfigure_full`, `networkd-link.c:1705-1706`): the other two
    /// ways in move on to `configuring` or `unmanaged` in the same step
    /// (`:1578-1581`, `:1722-1735`).
    Initialized,
    /// A `.network` file matched and networkd is configuring the link
    /// (`link_configure` asserts the link has one, `networkd-link.c:1255-1262`).
    Configuring,
    /// … and has configured it.
    Configured,
    /// networkd leaves the link alone: no `.network` file matches it, the one
    /// that does says `Unmanaged=yes`, or udev's `ID_NET_MANAGED_BY` names
    /// another manager (`link_get_network`, `link_enter_unmanaged`,
    /// `link_managed_by_us`, `networkd-link.c:1391-1494`). Every link on a
    /// host whose networkd has no `.network` files, `lo` included.
    Unmanaged,
    /// The link failed (`link_enter_failed`, `networkd-link.c:461-469`).
    /// Usually networkd took the link on and setting it up failed, but not
    /// always: `link_enter_failed` is also reached before networkd has
    /// looked for a `.network` file at all. A new link whose first
    /// `RTM_NEWLINK` it could not process, or whose udev check failed
    /// (`manager_rtnl_process_link`, `:3029-3050`), and a link whose
    /// `RTM_GETLINK` failed while networkd waited for udev
    /// (`link_getlink_handler_internal`, `:3093-3108`, from
    /// `link_initialized_handler`, `:1738-1750`) fail too. So a `failed`
    /// link is not always one a `.network` file matched, and one that no
    /// file matched has no `NetworkFile` ([`NetworkdLink::is_networkds_own`]).
    Failed,
    /// The kernel removed the link and networkd is dropping it (`link_drop`,
    /// `networkd-link.c:1148-1189`, which removes it from the list it answers
    /// `ListLinks` from in the same step).
    Linger,
    /// Nothing read: `Describe` failed, its JSON did not parse or has no such
    /// key, or networkd answered a word this list does not have. Undecided,
    /// like `pending` ([`Self::is_undecided`]): the read said nothing about
    /// the link, so it is no more a "no" than a "yes".
    #[default]
    Unknown,
}

impl AdministrativeState {
    fn parse(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "initialized" => Self::Initialized,
            "configuring" => Self::Configuring,
            "configured" => Self::Configured,
            "unmanaged" => Self::Unmanaged,
            "failed" => Self::Failed,
            "linger" => Self::Linger,
            _ => Self::Unknown,
        }
    }

    /// Whether networkd manages the link: it has taken the link on with a
    /// `.network` file and is still configuring it, has configured it, or
    /// failed to. `initialized`, `configuring`, `configured` and `failed`.
    ///
    /// The split is `systemd-networkd-wait-online`'s, networkd's own judge of
    /// which links networkd manages (`manager_link_is_online`,
    /// `src/network/wait-online/wait-online-manager.c:84-112`): `pending`
    /// "cannot determine whether the interface is managed or not",
    /// `unmanaged` is "not managed by networkd", and every other state is
    /// "being processed by networkd" or `configured`. It differs in one
    /// state: wait-online counts `linger` as being processed, and here it is
    /// not evidence, because every link passes through it on its way out,
    /// managed or not, and is gone from `ListLinks` by then. An
    /// [`Self::Unknown`] state is not evidence either.
    ///
    /// `failed` is counted, as wait-online counts it, although a `failed`
    /// link did not always get as far as a `.network` file
    /// ([`Self::Failed`]). The state alone cannot tell the two apart; the
    /// link's `NetworkFile` can, and [`NetworkdLink::is_networkds_own`]
    /// requires one.
    fn is_managed(self) -> bool {
        matches!(
            self,
            Self::Initialized | Self::Configuring | Self::Configured | Self::Failed
        )
    }

    /// Whether nothing is known yet about networkd managing the link:
    /// `pending`, or a state that could not be read ([`Self::Unknown`]).
    ///
    /// A networkd that has just started lists every link `pending` that it
    /// has not had udev's answer for: at start-up it asks the kernel for each
    /// link again (`RTM_GETLINK`) and decides only when that answer is in
    /// (`manager_start` → `link_check_initialized` → `link_initialized` →
    /// `link_call_getlink`, `networkd-manager.c:832-841`,
    /// `networkd-link.c:1752-1792`), in the same event loop that answers
    /// D-Bus (`networkd.c:119-125`). So the first read after networkd takes
    /// its name can find a link `pending` that it is about to configure.
    ///
    /// An unread state is undecided because it is not evidence either way
    /// (#1688). Read as a settled "no", one `Describe` that failed on the
    /// one link networkd manages kept the session on `NetworkManager` for
    /// good, since only an undecided reading is read again without an owner
    /// change.
    fn is_undecided(self) -> bool {
        matches!(self, Self::Pending | Self::Unknown)
    }
}

/// Whose `.network` file networkd applies to a link (#1688), from the
/// `NetworkFile` and `NetworkFileDropins` keys of its `Describe` JSON.
///
/// networkd writes both for every link it has a `.network` file for, and
/// only for those (`network_append_json`, `src/network/networkd-json.c:441-460`,
/// on `link->network`). That holds for every networkd that has `Describe`:
/// systemd 249 added the method and wrote `NetworkFile` on the same test
/// (`link_build_json`, `networkd-json.c` at v249, without
/// `NetworkFileDropins` yet), and 248 has no `Describe`. An `unmanaged`
/// link has none
/// (`link_get_network` answers `-ENOENT` before it hands the file over, and
/// `link_enter_unmanaged` drops it, `networkd-link.c:1391-1468`), nor does a
/// `pending` one. Each path is the one networkd found the file at, with the
/// directory's symlinks resolved and the file name's not (`ConfFile.result`,
/// `src/basic/conf-files.h:23`, filled in `files_add`,
/// `src/basic/conf-files.c:380-479`). So a file an operator symlinks into
/// `/etc/systemd/network` keeps its `/etc` path even when it points at one of
/// systemd's own.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum NetworkFile {
    /// `Describe` named no `.network` file: networkd applies none to the
    /// link, or the `Describe` failed (and the state is unread too). A link
    /// networkd manages with no file is one it failed before it looked for
    /// a file ([`AdministrativeState::Failed`]), which is not networkd
    /// running the host's network either.
    #[default]
    Unnamed,
    /// systemd's own: the file and each of its drop-ins lie where systemd
    /// installs its vendor `.network` files ([`is_systemd_vendor_path`]).
    Systemd,
    /// Someone else's: the file, or one of its drop-ins, lies anywhere else.
    Other,
}

impl NetworkFile {
    /// Classify a `Describe`'s `NetworkFile` (`file`, empty when the key is
    /// missing) and `NetworkFileDropins`.
    ///
    /// One drop-in outside systemd's own directories is enough for
    /// [`Self::Other`]: an operator who adds
    /// `/etc/systemd/network/80-container-ve.network.d/*.conf` to a vendor
    /// file has configured that link.
    fn classify(file: &str, dropins: &[String]) -> Self {
        if file.is_empty() {
            Self::Unnamed
        } else if is_systemd_vendor_path(file) && dropins.iter().all(|d| is_systemd_vendor_path(d))
        {
            Self::Systemd
        } else {
            Self::Other
        }
    }
}

/// Whether `path`, a `.network` file or a drop-in networkd read, lies in a
/// directory systemd installs its own `.network` files to, as opposed to
/// one an operator, a `NixOS` module or a generator writes (#1688).
///
/// networkd reads `.network` files from `NETWORK_DIRS`
/// (`src/libsystemd/sd-network/network-util.h:9`), which is
/// `CONF_PATHS("systemd/network")`: `/etc`, `/run`, `/usr/local/lib` and
/// `/usr/lib`, each followed by `systemd/network` (`src/basic/constants.h:45-49`).
/// nixpkgs' systemd adds its own `$out/lib/systemd/network` after those
/// (`pkgs/os-specific/linux/systemd/0003-add-rootprefix-to-lookup-dir-paths.patch`;
/// the built `systemd-networkd` carries the store path). systemd installs
/// its vendor files, `80-container-ve.network` and its siblings, into the
/// last of those: `/usr/lib/systemd/network`, or the store path on
/// `NixOS`. So systemd's own are:
///
/// - `/usr/lib/systemd/network/`, and `/lib/systemd/network/` on a distro
///   that still splits `/usr`;
/// - `/nix/store/<hash>-systemd-<version>/lib/systemd/network/`, or
///   `systemd-minimal-<version>` (the two nixpkgs `pname`s of the systemd
///   package, `pkgs/os-specific/linux/systemd/default.nix`'s
///   `pname ? "systemd"` and `systemdMinimal`'s in `all-packages.nix`):
///   the systemd package's own directory, and no other package's, however
///   like systemd its name reads (`systemd-netcfg`, `systemdunits`).
///
/// Everything else counts as an operator's, which keeps the rule
/// conservative:
///
/// - `/etc/systemd/network`, where `NixOS`'s `systemd.network.*` writes each
///   unit (`mkUnitFiles`, `nixos/modules/system/boot/networkd.nix`) and an
///   operator does;
/// - `/run/systemd/network`, where generators (netplan,
///   `systemd-network-generator`) write theirs;
/// - `/usr/local/lib/systemd/network`, the local administrator's.
fn is_systemd_vendor_path(path: &str) -> bool {
    let in_dir = |dir: &str| {
        path.strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| !rest.is_empty())
    };
    if in_dir("/usr/lib/systemd/network") || in_dir("/lib/systemd/network") {
        return true;
    }
    // `/nix/store/<32-character hash>-<name>/lib/systemd/network/…`, where
    // `<name>` is the systemd package's (`systemd-262.2`).
    path.strip_prefix("/nix/store/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(package, rest)| {
            package
                .split_once('-')
                .is_some_and(|(hash, name)| hash.len() == 32 && is_systemd_store_name(name))
                && rest
                    .strip_prefix("lib/systemd/network/")
                    .is_some_and(|file| !file.is_empty())
        })
}

/// Whether `name`, a store path's name after its hash, is the systemd
/// package's: `systemd-` or `systemd-minimal-`, then a version, which
/// starts with a digit ([`is_systemd_vendor_path`]).
fn is_systemd_store_name(name: &str) -> bool {
    name.strip_prefix("systemd-")
        .map(|rest| rest.strip_prefix("minimal-").unwrap_or(rest))
        .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
}

/// One link as networkd listed it: the [`Link`] the panel renders, and what
/// networkd is doing with it (#1688).
#[derive(Clone, Debug, Default)]
struct NetworkdLink {
    link: Link,
    administrative: AdministrativeState,
    /// Whose `.network` file networkd applies to it.
    network_file: NetworkFile,
}

impl NetworkdLink {
    /// Whether this link says networkd runs the host's network: networkd
    /// has taken it on ([`AdministrativeState::is_managed`]) with a
    /// `.network` file or drop-in that is not systemd's own
    /// ([`NetworkFile::Other`]).
    ///
    /// Both of the others leave it out. [`NetworkFile::Systemd`] is a link
    /// only systemd's vendor files configure, such as a container's `ve-`
    /// link. [`NetworkFile::Unnamed`] on a managed state is a `failed` link
    /// networkd failed before it looked for a file (or that same link
    /// `initialized` again for as long as a reconfigure waits on the kernel,
    /// `link_reconfigure_full`, `networkd-link.c:1705-1706`): every networkd
    /// that has `Describe` names the file of a link that has one
    /// ([`NetworkFile`]). Counted, one such reading flipped the session off
    /// `NetworkManager` for as long as that networkd ran, since only
    /// networkd stopping switches back (#1706 review).
    fn is_networkds_own(&self) -> bool {
        self.administrative.is_managed() && self.network_file == NetworkFile::Other
    }
}

/// What one reading says about whether networkd manages the host's network
/// ([`networkd_manages`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Manages {
    /// At least one link is networkd's own ([`NetworkdLink::is_networkds_own`]).
    Yes,
    /// None is, and none is waiting to be decided: on a `NetworkManager` box,
    /// every link `unmanaged`, configured only by systemd's own files, or
    /// failed before networkd looked for a file.
    No,
    /// None is, but at least one link is `pending` or could not be read
    /// ([`AdministrativeState::is_undecided`]): a later reading may say Yes.
    NotYet,
}

/// Whether networkd manages any of the links in one reading (#1688): the
/// test the start-up probe ([`probe_link_backend`]) and the mid-session switch
/// ([`takes_over`]) both apply, from here, so they cannot drift.
///
/// `ListLinks` lists every kernel link, `lo` and the links another manager
/// configures included (`method_list_links` walks the whole
/// `links_by_index`, `src/network/networkd-manager-bus.c:24-59`), so the
/// rule cannot be "networkd lists a link": every running networkd passes
/// that, which is what #1688 found. It is "a link networkd lists is its own".
fn networkd_manages(links: &[NetworkdLink]) -> Manages {
    if links.iter().any(NetworkdLink::is_networkds_own) {
        Manages::Yes
    } else if links.iter().any(|l| l.administrative.is_undecided()) {
        Manages::NotYet
    } else {
        Manages::No
    }
}

/// Decide which backend should source the link list.
///
/// Prefers networkd **only when it manages a link** ([`networkd_manages`],
/// #1688). On a `NetworkManager`-managed host `ListLinks` either errors
/// (networkd not running) or lists the kernel's links with every one of them
/// `unmanaged`, in which case we fall through to `NetworkManager` if the
/// `org.freedesktop.NetworkManager` bus name is present (mirroring
/// [`crate::wifi_backend::probe_backend`]). Until #1688 the test was "networkd
/// lists a link", which every running networkd passes, since it lists `lo`.
/// When the bus confirms neither is
/// available we return [`LinkBackend::None`]. The service then publishes no
/// links and waits for networkd to take its name ([`until_networkd_takes_over`],
/// #1680) instead of standing down.
///
/// A probe that *fails* is not the same as one reporting no `NetworkManager`
/// (#607): the selection is revisited only when networkd gains an owner, and
/// in favour of `NetworkManager` only once networkd has lost its own, or
/// `NetworkManager` takes its name while networkd manages nothing
/// ([`until_networkd_stops`]), so an inconclusive probe falls back to
/// whichever source can still recover on its own rather than to
/// [`LinkBackend::None`], which would latch an empty link list. That is the
/// one verdict that picks a networkd managing none of its links on a host
/// that may run `NetworkManager`: an inconclusive `NetworkManager` probe and
/// a networkd that answered ([`backend_without_a_managing_networkd`]).
async fn probe_link_backend() -> LinkBackend {
    // Does networkd manage any link? `read_networkd_links` errors when the
    // network1 name isn't on the bus; an answer whose links are none of them
    // networkd's means networkd is running but not managing anything (e.g. an
    // NM-managed box where networkd is installed-but-idle). Either way, prefer
    // NM if it can fill the list. A link networkd has not decided about yet
    // (`Manages::NotYet`) counts as not managed here: on that verdict the
    // `NetworkManager` arm's watch reads networkd again at once, and again
    // on a timer while the verdict stands (`recheck_after`), so a networkd
    // that goes on to manage the link is still picked up.
    //
    // The read is sent `no_auto_start()` (#1652), so a networkd that is
    // enabled but stopped answers `NameHasNoOwner` here rather than being
    // started by the probe: an error like any other, so it takes the same
    // `Err` arm a networkd that is not enabled always took. With no
    // NetworkManager either, the verdict is then `LinkBackend::None`, as for
    // a networkd that is not enabled. The probe is not made again, but a
    // networkd that starts after it is still picked up: the service watches
    // for its owner on either of those verdicts (#1680,
    // `until_networkd_takes_over`).
    let networkd_answered = match read_networkd_links().await {
        Ok(links) => match networkd_manages(&links) {
            Manages::Yes => return LinkBackend::Networkd,
            manages => {
                tracing::info!(
                    links = links.len(),
                    ?manages,
                    "networkd manages none of its links; checking NetworkManager"
                );
                true
            }
        },
        Err(e) => {
            tracing::info!(error = ?e, "networkd unreachable; checking NetworkManager");
            false
        }
    };

    backend_without_a_managing_networkd(
        networkd_answered,
        &crate::wifi_backend::probe_backend().await,
    )
}

/// The probe's verdict once networkd has not claimed the host, from whether
/// networkd answered at all (managing none of its links, or none yet) and
/// what the `NetworkManager` probe (`nm`) found. Split out of
/// [`probe_link_backend`] so each arm is pinned without a bus.
///
/// `NetworkManager` present wins. With it absent, an answering networkd is
/// kept, managing nothing or not; a `NetworkManager` that starts later takes
/// the list from a networkd that manages nothing (#1688,
/// [`until_networkd_stops`]). With the `NetworkManager` probe inconclusive,
/// an answering networkd is kept too (#607): nothing says `NetworkManager` is
/// there, networkd answered, and its `listen` loop re-polls. This is the one
/// arm where a networkd that manages none of its links can be picked on a
/// host that runs `NetworkManager`, and a `NetworkManager` that ran all along
/// takes no name the watch can see, so the list moves to it only once it
/// next starts, or networkd stops.
fn backend_without_a_managing_networkd(
    networkd_answered: bool,
    nm: &Result<BackendChoice, crate::wifi_backend::ProbeError>,
) -> LinkBackend {
    match nm {
        Ok(BackendChoice::NetworkManager) => LinkBackend::NetworkManager,
        Ok(_) if networkd_answered => {
            // networkd answered (just managing no link yet) and NM isn't
            // present — keep networkd as the source so its listen loop's
            // periodic refresh picks up interfaces as they enrol.
            LinkBackend::Networkd
        }
        // The bus answered: neither networkd nor NetworkManager is usable.
        Ok(_) => LinkBackend::None,
        Err(e) if networkd_answered => {
            // Inconclusive probe (#607) — we do NOT know that NM is absent, so
            // we must not read the failure as a negative. networkd at least
            // answered, and its listen loop re-polls, so prefer it.
            tracing::warn!(
                error = %e,
                "networkd: NetworkManager probe was inconclusive; keeping networkd as the \
                 link source since it answered"
            );
            LinkBackend::Networkd
        }
        Err(e) => {
            // Neither source has been ruled in *or out*. Picking `None` here is
            // what latched #607: it leaves the link list permanently empty even
            // once the bus recovers. The NM watcher re-polls every 5s, so it
            // self-heals if NM does turn up; the cost if NM genuinely never
            // appears is a periodic "reading NetworkManager's links failed"
            // warn, which beats an inert service.
            tracing::error!(
                error = %e,
                "networkd: NetworkManager probe was INCONCLUSIVE and networkd is unreachable \
                 — this is not evidence that NetworkManager is absent. Sourcing links from \
                 NetworkManager anyway; its watcher re-polls and will recover if the bus \
                 comes back (issue #607)."
            );
            LinkBackend::NetworkManager
        }
    }
}

// ── Startup refresh retry (issue #621) ───────────────────────────────────────
//
// The retry *mechanism* — schedule, attempt budget, the pure `Proceed`/`Retry`/
// `GiveUp` decision — lives in `crate::retry`, shared with `wifi`'s backend
// probe since #646. The two paths retry the same class of transient system-bus
// failure, and someone debugging one while reading the journal of the other must
// not find two different behaviours; before #646 that was kept true by a pair of
// doc comments pointing at each other by hand.
//
// What stays here is the *judgement*: why this policy is unbounded, and what
// each attempt logs.

/// The policy the [`LinkBackend::Networkd`] arm runs: **unbounded** retry with
/// capped backoff.
///
/// Attempt 1 is immediate; each retry waits 0.5s doubled per elapsed attempt and
/// clamped at 8s, so the schedule settles into one refresh every 8s for as long
/// as networkd stays unreachable. The numbers match `wifi`'s `PROBE_RETRY`
/// (#634) on purpose — same failure class, same journal cadence.
///
/// **Why unbounded.** This file already answered the question just above, in
/// [`probe_link_backend`]'s inconclusive-probe arm: picking the inert verdict
/// "leaves the link list permanently empty even once the bus recovers … the cost
/// if NM genuinely never appears is a periodic warn, which beats an inert
/// service". The same reasoning applies here, and more directly: a bound means
/// that whenever networkd takes longer than the bound to come up, the user lands
/// in exactly the state #621 reports — the panel stuck on "no link manager has
/// answered yet" with `systemctl --user restart trollshell` the only cure. That
/// is the bug this closes, reintroduced on a longer fuse. A bound cannot be
/// justified by its own give-up being logged, either: that argues for having a
/// bound from the visibility of the bound being wrong.
///
/// **Visibility is preserved without the latch.** Every failed attempt logs at
/// `error!` and a retry that finally lands logs a `RECOVERED` line carrying the
/// attempt count — a quiet self-heal would trade a visible permanent bug for an
/// invisible intermittent one, which is worse for exactly the reporter's
/// situation (nothing in the UI hinted anything had failed). Logging every
/// attempt rather than every Nth is safe *because* the backoff caps at 8s: a
/// permanently dead networkd stays loud in the journal instead of degrading into
/// a silent poll, and it cannot become the 2s flood the old comment feared.
///
/// **The policy is one field to change.** A bounded policy is
/// `max_attempts: Some(n)` and nothing else; `the_shipped_policy_never_goes_inert`
/// asserts the shipped default is not.
///
/// Unlike `wifi`'s probe this path has no verdict to weigh before consulting the
/// policy: a `refresh` either read the links or could not, and "could not" is
/// never a fact about the host here — the backend was already elected.
///
/// The schedule's own invariants — a nonzero first delay, a ceiling that is
/// actually reached — are asserted over *every* shipped policy in `retry`'s
/// tests (#665), not here.
pub(crate) const STARTUP_REFRESH_RETRY: retry::Policy = retry::Policy {
    max_attempts: None,
    initial: Duration::from_millis(500),
    max_backoff: Duration::from_secs(8),
};

/// Seed the link list from networkd, retrying while [`refresh`] fails.
///
/// Returns `true` once a refresh has landed — i.e. once it is worth entering the
/// `listen` loop. `false` means the policy stopped asking first, which the
/// shipped unbounded [`STARTUP_REFRESH_RETRY`] never does.
async fn seed_links(
    policy: retry::Policy,
    links_out: &Mutable<Vec<Link>>,
    primary_out: &Mutable<Option<Link>>,
    source_out: &Mutable<LinkSource>,
    verdict_out: &tokio::sync::watch::Sender<Manages>,
) -> bool {
    let mut attempt: u32 = 1;
    loop {
        let outcome = refresh(links_out, primary_out, source_out, verdict_out).await;
        // Rendered up front so the log arms below can name the failure. Empty on
        // `Ok`, which only ever reaches the `Proceed` arm.
        let reason = outcome
            .as_ref()
            .err()
            .map_or_else(String::new, ToString::to_string);

        match policy.step(&outcome, attempt) {
            retry::Step::Proceed => {
                // Only announce a recovery if there was something to recover
                // from; the ordinary first-try success stays quiet.
                if attempt > 1 {
                    tracing::warn!(
                        attempts = attempt,
                        "networkd: startup refresh RECOVERED — an earlier attempt could not read \
                         networkd's links, and a retry has now succeeded. The link panel is \
                         populating without a shell restart (issue #621)."
                    );
                }
                return true;
            }
            retry::Step::Retry { after } => {
                // Logged on *every* attempt, not every Nth: the backoff caps at
                // 8s, so an unreachable networkd stays loud here rather than
                // degrading into a silent poll. See `STARTUP_REFRESH_RETRY`.
                tracing::error!(
                    attempt,
                    retry_in_secs = after.as_secs_f64(),
                    error = %reason,
                    "networkd: startup refresh FAILED — the backend probe already established \
                     that systemd-networkd is the link source on this host, so this is a \
                     transient read failure, NOT a finding that networkd is absent. Retrying \
                     until it answers; this line repeating means networkd is still unreachable, \
                     and a `startup refresh RECOVERED` line follows once it heals (issue #621)."
                );
                tokio::time::sleep(after).await;
                attempt += 1;
            }
            retry::Step::GiveUp => {
                tracing::error!(
                    attempts = attempt,
                    error = %reason,
                    "networkd: startup refresh STILL FAILING after every retry — giving up and \
                     staying inert. The link panel will report that nothing has answered for the \
                     rest of this session; run `systemctl --user restart trollshell` once \
                     networkd is up (issue #621)."
                );
                return false;
            }
        }
    }
}

impl Service for NetworkdService {
    type Handles = NetworkdHandles;

    fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
        let handles = NetworkdHandles::default();
        let links_writer = handles.links.clone();
        let primary_writer = handles.primary.clone();
        let source_writer = handles.source.clone();

        // The link picture is also read *off* the main thread, by sibling
        // services' tokio tasks — see [`shared_primary`].
        shared::insert(NetworkdShared {
            primary: handles.primary.clone(),
        });

        // Plain `spawn_supervised` since #1680: `run` does not return. The
        // `LinkBackend::None` arm used to fall off the end, and was spawned
        // bounded (#1174) for that; it now waits for a networkd that starts
        // later. Since #1688 a `seed_links` that answers `false` (unreachable
        // under `STARTUP_REFRESH_RETRY`: `max_attempts: None`, so
        // `Step::GiveUp` cannot be reached) ends only the source that the
        // watch for networkd stopping runs beside, which says so at `warn!`.
        spawn_supervised("networkd", move || {
            run(
                links_writer.clone(),
                primary_writer.clone(),
                source_writer.clone(),
            )
        });

        handles
    }
}

/// The service's task: probe, source the links from the backend the probe
/// picked, switch to networkd if it starts later (#1680), and back to
/// `NetworkManager` if networkd stops, or `NetworkManager` starts while
/// networkd manages nothing (#1688). It does not return.
async fn run(
    links_out: Mutable<Vec<Link>>,
    primary_out: Mutable<Option<Link>>,
    source_out: Mutable<LinkSource>,
) {
    let mut backend = probe_link_backend().await;
    // Publish what the verdict alone establishes — for the two named
    // backends that is nothing at all, since one of them is an optimistic
    // fallback. See `LinkBackend::initial_source`.
    source_out.set_neq(backend.initial_source());
    // The probe's networkd is seeded before it is listened to (#621). One
    // that took over has published the reading that decided it already.
    let mut seed = backend == LinkBackend::Networkd;
    loop {
        backend = match backend {
            LinkBackend::Networkd => {
                let seed = std::mem::take(&mut seed);
                // What the seed's and `listen`'s readings say networkd
                // manages, for the stop watch (#1726). One channel for as
                // long as networkd is the source, owned here: `listen_forever`
                // restarts `listen` on the same sender, so a restart neither
                // cuts the stop watch off nor resends a verdict it has seen.
                let (verdict_out, verdict) = tokio::sync::watch::channel(Manages::Yes);
                let (handover, links) = until_networkd_stops(verdict, async {
                    // Seed the list, retrying until networkd answers. A
                    // failure here is NOT evidence that networkd is absent:
                    // this is reached only after `probe_link_backend`
                    // established that networkd IS the backend, so a refresh
                    // failing microseconds later is transient by
                    // construction — networkd restarting, a D-Bus hiccup,
                    // `ServiceUnknown` mid `systemctl restart
                    // systemd-networkd`. The genuinely-absent case is
                    // `LinkBackend::None`, handled below; a networkd that
                    // stopped for good is the watch this runs beside.
                    //
                    // This used to `return` on the first failure, which
                    // latched `LinkSource::Unknown` — "no link manager has
                    // answered yet" — for the rest of the process lifetime,
                    // curable only by restarting the shell (#621). See
                    // `STARTUP_REFRESH_RETRY` for why the retry is unbounded
                    // and why it stays audible.
                    if seed
                        && !seed_links(
                            STARTUP_REFRESH_RETRY,
                            &links_out,
                            &primary_out,
                            &source_out,
                            &verdict_out,
                        )
                        .await
                    {
                        return;
                    }
                    listen_forever(&links_out, &primary_out, &source_out, &verdict_out).await;
                })
                .await;
                fall_back(
                    handover,
                    links,
                    &LinkHandles {
                        links: &links_out,
                        primary: &primary_out,
                        source: &source_out,
                    },
                );
                LinkBackend::NetworkManager
            }
            LinkBackend::NetworkManager => {
                tracing::info!(
                    "networkd: sourcing link list from NetworkManager (networkd not managing); \
                     switching to systemd-networkd if it starts managing a link"
                );
                let links = until_networkd_takes_over(
                    LinkBackend::NetworkManager,
                    crate::networkd_nm::run_nm_links_watcher(
                        links_out.clone(),
                        primary_out.clone(),
                        source_out.clone(),
                    ),
                )
                .await;
                take_over(
                    LinkBackend::NetworkManager,
                    links,
                    &links_out,
                    &primary_out,
                    &source_out,
                );
                LinkBackend::Networkd
            }
            LinkBackend::None => {
                // A positive finding, already published above as
                // `LinkSource::Unavailable`: consumers can say "no link
                // manager" instead of rendering the empty list as "Offline".
                tracing::info!(
                    "networkd: no link backend available; waiting for systemd-networkd to start"
                );
                let links =
                    until_networkd_takes_over(LinkBackend::None, std::future::pending()).await;
                take_over(
                    LinkBackend::None,
                    links,
                    &links_out,
                    &primary_out,
                    &source_out,
                );
                LinkBackend::Networkd
            }
        };
    }
}

/// networkd's `listen`, reconnected for the life of the task.
///
/// The 2s retry below is untouched, but not for the reason this comment used
/// to give (#665): it does *not* only cover a `listen` that had been
/// established and dropped. `listen` opens with its own initial `refresh`,
/// so this loop also covers a `listen` that was never established — i.e. a
/// networkd that died between the seed (or the switch, #1680) and that
/// refresh. Since #1724 that refresh is the only way `listen` returns: it
/// polls on a timer for good after it, and has no subscription whose stream
/// could end.
///
/// That is still a milder failure than #621: the seed has already published
/// `LinkSource::Networkd`, so a later death leaves the link list *stale*, not
/// indeterminate, and it self-heals when networkd returns. The observability
/// gap is real though — a post-seed recovery shows up as this loop's `warn!`
/// going quiet, **not** as a `startup refresh RECOVERED` line, so grepping
/// for that line will not evidence a real self-heal. This used to be an
/// uncapped flat 2s cadence; #646's second half moved it onto
/// `retry::RECONNECT_RETRY`, resetting the attempt count after a `listen`
/// that stayed up at least `retry::RECONNECT_RESET_AFTER` so a merely-flaky
/// networkd doesn't ratchet to the 30s ceiling and stay there. #806 moved the
/// counter itself into `retry::ReconnectBackoff`: the reset/read/advance
/// ordering it encodes was hand-rolled here (and in three sibling loops), and
/// hand-rolled wrong — the reset landed a cycle late, so a run that stayed
/// healthy for hours still reconnected at the ratcheted delay. All this loop
/// owns now is the clock and the `warn!`.
///
/// Every `listen` it starts sends its verdicts on the one `verdict_out` it
/// is given (#1726), which `run` owns for as long as networkd is the
/// source: the stop watch's receiver outlives each restart, and keeps the
/// last verdict sent across it, so a restarted `listen` whose reading has
/// not changed sends nothing.
async fn listen_forever(
    links_out: &Mutable<Vec<Link>>,
    primary_out: &Mutable<Option<Link>>,
    source_out: &Mutable<LinkSource>,
    verdict_out: &tokio::sync::watch::Sender<Manages>,
) {
    let mut backoff = retry::ReconnectBackoff::new();
    loop {
        let started = std::time::Instant::now();
        let Err(e) = listen(links_out, primary_out, source_out, verdict_out).await;
        let delay = backoff.delay_after_run(started.elapsed());
        tracing::warn!(?delay, error = ?e, "networkd error, reconnecting");
        tokio::time::sleep(delay).await;
    }
}

// ── A networkd that starts after the shell (#1680) ───────────────────────────

/// How soon [`until_networkd_takes_over`] reads networkd's links again
/// without having been woken: after a read that failed for a reason other
/// than networkd not running, every time, and after the first
/// [`NETWORKD_RECHECK_FAST_TRIES`] readings in a row with a link networkd
/// has not decided about yet ([`Manages::NotYet`], #1688).
///
/// A failed read is read again on the same terms as `bluetooth`'s
/// `BLUEZ_RECHECK` and `wifi`'s `IWD_RECHECK` re-ask for their owner waits:
/// the same 10 s, every time, with no back-off. Only undecided readings,
/// which those waits have no counterpart of, slow down to
/// [`NETWORKD_RECHECK_SLOW`] ([`recheck_after`]).
///
/// The watch for networkd stopping ([`fallback_reading`], #1688) waits the
/// same 10 s on the same terms: before it asks the bus again about networkd's
/// name after a question the bus did not answer, and before it reads again a
/// `NetworkManager` that is running and failed to answer. When it checks
/// whether networkd manages a link because `NetworkManager` started, it
/// reads networkd again on this schedule too, until
/// [`NETWORKD_RECHECK_FAST_TRIES`] undecided readings in a row, after which
/// it reads networkd as managing nothing ([`Fallback::after_checking`],
/// #1718 review).
///
/// It is also how long either watch waits for the bus to install its
/// `NameOwnerChanged` rule before it asks without it, and, while the rule
/// is not in, how often the stop watch asks for networkd's owner (and, with
/// neither daemon running, for `NetworkManager`'s too, the #1738 review),
/// and how often the takeover watch reads a networkd that is not running
/// and asks whether `NetworkManager` still has its name ([`OwnerRule`],
/// #1713 review, LOW-3): before the rule first lands, and since #1710 also
/// after a reconnect has cost it.
const NETWORKD_RECHECK: Duration = Duration::from_secs(10);

/// How many undecided readings in a row ([`Manages::NotYet`])
/// [`until_networkd_takes_over`] reads again [`NETWORKD_RECHECK`] apart
/// before it slows down to [`NETWORKD_RECHECK_SLOW`]. Three cover a networkd
/// that has just started: udev answers for a link in well under a second,
/// so a link still undecided 30 s on is one that stays so (#1688). The
/// stop watch's check ([`Fallback::after_checking`]) reads such a link as
/// none managed after that many, rather than slow down (#1718 review).
const NETWORKD_RECHECK_FAST_TRIES: u32 = 3;

/// How often [`until_networkd_takes_over`] reads networkd again once
/// [`NETWORKD_RECHECK_FAST_TRIES`] undecided readings in a row have not
/// settled it: a link stuck `pending`, or a networkd whose `Describe` keeps
/// failing, which leaves every link unread. Without it such a networkd was
/// read every 10 s for the session. A read that fails outright is not slowed
/// down: networkd may be there and about to answer.
const NETWORKD_RECHECK_SLOW: Duration = Duration::from_mins(1);

/// How often [`until_networkd_takes_over`] reads networkd again while
/// `NetworkManager` is the link source and networkd answers that it manages
/// none of its links ([`Manages::No`], [`NextRead::Idle`]; #1722).
///
/// Nothing else would read such a networkd again until it next changed
/// hands: its reading is settled, so none of the other re-check timers
/// applies, and a networkd that starts managing a link while it runs (an
/// operator adds a `.network` file and runs `networkctl reload`) does not
/// change hands. So the list stayed on `NetworkManager` until networkd
/// restarted or the subscription had a hole.
///
/// networkd does announce the change itself, as a `PropertiesChanged` on
/// the link's own object (systemd 262.2: `AdministrativeState` is
/// `SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE`, `networkd-link-bus.c:700`, and
/// `link_set_state` sends it on every change, `networkd-link.c:389`; a
/// reload reconfigures every link, `networkd-manager.c:1307-1314`, which
/// sets a newly matched link `initialized`, `networkd-link.c:1578`). But a
/// link's object is `/org/freedesktop/network1/link/_3<ifindex>`, one per
/// link, and `hytte-bus`'s `signals()` subscribes one exact path (a
/// `zbus::Proxy` per subscription), with no `path_namespace` match. One
/// subscription per listed link would miss every link that appears later,
/// and each would be one more rule that can lapse in a hole. So the watch
/// reads again on a timer instead.
///
/// A minute is the pace the watch already reads a networkd that stays
/// undecided at ([`NETWORKD_RECHECK_SLOW`]). Each read is one `ListLinks`
/// and a `Describe` and a `Get` per link, every one sent `no_auto_start()`,
/// so a networkd that has stopped is not started by it; and an operator who
/// has just run `networkctl reload` sees the panel follow within the
/// minute. It runs only while `NetworkManager` is the source (with its name
/// held, or its grace period running) and networkd answers managing
/// nothing: from no source any answer takes over at once ([`takes_over`]),
/// a networkd that is not running is waited for on the bus, and one that
/// loses its name while the timer runs cancels it ([`takeover_reading`]).
/// A switch it leads to goes through the takeover rule and [`take_over`]
/// like any other, so it needs a decided reading in which networkd manages
/// a link. On a reading that holds still that cannot flap: the stop watch
/// that runs once networkd is the source keeps a networkd that manages a
/// link. One that toggles (a device that comes and goes) is what this timer
/// bounds: the watch reads networkd at once after a switch to
/// `NetworkManager` and then not for a minute, so each stay on
/// `NetworkManager` lasts a minute and the list moves each way at most once
/// a minute (#1725 review; the module doc's "A networkd that stops managing
/// its links"). The other way has no such timer since #1726: the stop watch
/// moves on `listen`'s 5 s poll. While the watch's rule is not in, no loss
/// of `NetworkManager`'s name reaches the watch, so it asks the bus whether
/// `NetworkManager` still has its name every [`NETWORKD_RECHECK`], and
/// before this re-read, which keeps its minute (#1724; #1710 made the
/// question apply to a rule lost on a reconnect too, and the #1738 review,
/// LOW-3, gave it a timer of its own, where #1710 as first built read the
/// idle networkd every 10 s to ask it). With the rule in, a hole asks
/// instead (#1725 review), and so does this re-read after a question the
/// bus left unanswered (#1710).
const NETWORKD_IDLE_RECHECK: Duration = Duration::from_mins(1);

/// How long [`until_networkd_takes_over`] waits before reading networkd
/// again on its own, after `undecided` undecided readings in a row that
/// nothing from the bus woke ([`NETWORKD_RECHECK`], then
/// [`NETWORKD_RECHECK_SLOW`]). A failed read waits `recheck_after(0)`. The
/// stop watch's check of a networkd beside a `NetworkManager` that started
/// waits the same for as long as it waits
/// ([`Fallback::after_checking`], #1688): the fast tries alone.
fn recheck_after(undecided: u32) -> Duration {
    if undecided < NETWORKD_RECHECK_FAST_TRIES {
        NETWORKD_RECHECK
    } else {
        NETWORKD_RECHECK_SLOW
    }
}

/// Run `source` until systemd-networkd is running with a reading that makes
/// it the link source in place of `from` ([`takes_over`]), and return that
/// reading. See the module doc's "A networkd that starts after the shell".
///
/// `source` is what publishes the links meanwhile: the `NetworkManager`
/// watcher, or nothing (`pending`) when `from` is [`LinkBackend::None`]. It
/// runs [`beside`] the watch for networkd, and is dropped before the caller
/// publishes networkd's reading.
///
/// The watch reads its subscription with `items()`, markers included: a
/// `Resubscribed` or `Lagged` is a hole an owner change may have fallen into,
/// and [`takeover_reading`] reads networkd again on one. `n6` in
/// `real_bus` pins that through this function's own subscription (#1688).
///
/// From [`LinkBackend::NetworkManager`] it follows `NetworkManager`'s name
/// too, with [`NETWORKD_STOP_GRACE`] as the grace period (#1718 review): see
/// the module doc's "A `NetworkManager` that stops while it has the list".
async fn until_networkd_takes_over(
    from: LinkBackend,
    source: impl Future<Output = ()>,
) -> Vec<NetworkdLink> {
    let takeover = takeover_reading(
        from,
        || {
            let sub = name_owner_changed();
            let items = sub.items();
            (sub, items)
        },
        read_networkd_links,
        networkmanager_has_owner,
        recheck_after,
        NETWORKD_STOP_GRACE,
    );
    beside(takeover, source, from).await
}

/// Poll `watch` and `source` together until `watch` ends, and return what it
/// returned: [`until_networkd_takes_over`] and [`until_networkd_stops`], with
/// `source` the backend `from`'s publisher.
///
/// `source` is polled beside the watch, not paused while the watch reads: a
/// call of its own left in flight and unpolled while this task awaits another
/// call on the same bus could deadlock the task (#1657). It is dropped when
/// this returns, mid-call or not, so no write of its own can follow the
/// reading the caller publishes next. Every source runs forever; one that
/// returns is a backstop, not a path, said once, and the watch goes on.
async fn beside<T>(
    watch: impl Future<Output = T>,
    source: impl Future<Output = ()>,
    from: LinkBackend,
) -> T {
    let mut source = std::pin::pin!(source);
    let mut watch = std::pin::pin!(watch);
    let mut source_running = true;
    loop {
        tokio::select! {
            reading = &mut watch => return reading,
            () = &mut source, if source_running => {
                source_running = false;
                tracing::warn!(
                    ?from,
                    "networkd: the link source returned; still watching for systemd-networkd"
                );
            }
        }
    }
}

/// [`until_networkd_takes_over`]'s watch for networkd, with the subscription,
/// the read and the re-check interval injected, so a test can record the
/// order and drive it without a bus under paused time.
///
/// Subscribes (`subscribe`, which takes the receiver too), waits for the bus
/// to have the match rule, then reads (`read`), in that order
/// ([`subscribe_then_snapshot`], #1551). That first read covers a networkd
/// that started between the start-up probe and the rule. The wait for the
/// rule gives up after [`NETWORKD_RECHECK`] and the read goes out without
/// it, and a rule that lands later wakes the watch as a marker does
/// ([`OwnerRule`], #1713 review, LOW-3). After a reading
/// that does not take over, it waits for the next sign that networkd may
/// have started (its name gaining an owner, or a marker, off
/// [`next_owner_sign`]) and reads again. Three kinds of read also read
/// again on a timer, since no owner change is coming for any of them:
///
/// - one that failed for any reason but networkd not running: networkd may
///   be there and have failed to answer;
/// - one with a link networkd has not decided about yet, or whose state could
///   not be read, and none it manages ([`Manages::NotYet`], #1688): a
///   networkd that has just started lists a link before udev's answer for it
///   is in, and only a later reading says whether networkd manages it;
/// - one in which networkd answers that it manages none of its links
///   ([`NextRead::Idle`], #1722), every [`NETWORKD_IDLE_RECHECK`]: a
///   networkd that runs can start managing a link without changing hands
///   (`networkctl reload`). Only a reading judged by the `NetworkManager`
///   rule can be one, since the rule from no source takes any answer.
///   networkd losing its name cancels that timer: a networkd that is not
///   running is waited for on the bus, not read on a timer.
///
/// And while the rule is not in, since no owner change reaches the watch
/// then (#1710): before the rule first lands, and since a reconnect cost it
/// until the bus installs it again ([`OwnerRule`]). A reading with no timer
/// of its own, networkd not running, is read again [`NETWORKD_RECHECK`]
/// after it, or after the rule went if that is later (the design's Q2,
/// answer A); until #1710 such a networkd was not read again on a bus that
/// refused the rule. Every other reading keeps its own timer, so an idle
/// networkd is still read a minute apart and an undecided one on its
/// back-off: they run already, and reading all of them every 10 s would cost
/// a `Describe` and a `Get` per link each time, and on a systemd older than
/// 249 a `warn!` per link (the #1738 review, LOW-3; #1710 as first built
/// read them every 10 s too).
///
/// The timer is `recheck(n)`, and only undecided readings back off on it
/// ([`recheck_after`]):
///
/// - After an undecided reading, `n` is how many undecided readings in a
///   row came before it, each followed by a timer that ran out.
/// - After a failed read, `n` is 0: the first interval, as before the
///   back-off. A failed read says nothing about the links, so it neither
///   adds to that count nor ends it.
///
/// The count goes back to 0 when networkd answers with anything other than
/// "undecided", or is not running, and on a sign from the bus (an owner
/// change or a marker): a networkd that has started again is again one
/// whose links may be about to settle.
///
/// From [`LinkBackend::NetworkManager`] it also follows `NetworkManager`'s
/// name (#1718 review, [`NmName`]). Its loss starts a grace period of
/// `grace`, with no read; `NetworkManager` taking its name back ends it,
/// again with no read. At its end networkd is read, with the count at 0, and
/// from then on until `NetworkManager` takes its name again every reading is
/// judged by the rule from [`LinkBackend::None`]: any answer takes over.
/// Those reads race the subscription ([`read_beside_nm`]), so a
/// `NetworkManager` back while one is in flight puts the rule back before
/// it is judged (#1718 re-review).
///
/// A loss before the rule was in place reached nobody, so before the watch
/// first waits it asks the bus whether `NetworkManager`'s name has an owner
/// (`nm_has_owner`, after the first read and so after the rule; #1718
/// re-review, LOW 2). No owner starts the grace period there
/// ([`NmName::after_asking`]); an answer the bus could not give leaves the
/// watch taking `NetworkManager` to hold its name, as it did before it
/// asked. A loss inside a hole in the subscription reached nobody either,
/// so a hole, and the rule landing late, asks the same question before
/// networkd is read (#1725 review, LOW 3): a `NetworkManager` gone starts
/// its grace period there too, and networkd is read at its end by the rule
/// from no source.
///
/// While the rule is not in no hole comes, so there the question is asked
/// every [`NETWORKD_RECHECK`] instead, after the last read, the last
/// question, or the rule going, whichever is latest, and before every read
/// (#1724; since #1710 for a rule lost on a reconnect too, and not only at
/// the idle re-read; since the #1738 review, LOW-3, on its own timer
/// rather than as a read of networkd). The read at the end of a grace
/// period asks too, since a `NetworkManager` back inside it reaches nobody
/// either (the #1738 review, LOW-2). After a question the bus left
/// unanswered, which said nothing either way, every read asks first,
/// whatever woke the watch (#1710, the #1725 re-check; networkd's own owner
/// change and the end of a grace period since the #1738 review, NIT-1).
/// Where the read at the end of a grace period asks, `NetworkManager` is
/// taken, and said, to be gone only once the question has found no owner
/// (#1739): one back inside the grace period is said back within it, not
/// gone and then back.
/// And since #1710 the question is asked wherever the watch is, not only
/// while it takes `NetworkManager` to hold its name: an owner is a
/// `NetworkManager` back whose owner change went missing, which ends its
/// grace period or undoes [`NmName::Gone`], where until then it was taken
/// to be gone and the list bounced through networkd (the #1725 re-check's
/// NIT). No owner starts the grace period only from [`NmName::Held`].
async fn takeover_reading<H, S, R, F, FO>(
    from: LinkBackend,
    subscribe: impl FnOnce() -> (H, S),
    read: R,
    nm_has_owner: impl Fn() -> FO,
    recheck: impl Fn(u32) -> Duration,
    grace: Duration,
) -> Vec<NetworkdLink>
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
    R: Fn() -> F,
    F: Future<Output = Result<Vec<NetworkdLink>>>,
    FO: Future<Output = Result<bool, hytte_bus::BusError>>,
{
    use tokio::time::{Instant, timeout_at};

    // The handle has to outlive the loop: its stream ends when the last
    // handle goes.
    let ((owner_rule, mut items), mut reading) = subscribe_then_snapshot(
        || {
            let (sub, items) = subscribe();
            (
                OwnerRule::new(sub, "the watch for systemd-networkd starting"),
                items,
            )
        },
        &read,
    )
    .await;
    let mut undecided: u32 = 0;
    let mut nm = NmName::Held;
    // Whether the bus left the last question about `NetworkManager`'s name
    // unanswered: every read on a timer then asks again, until one is
    // answered (#1710, from the #1725 re-check).
    let mut unanswered = false;
    // Asked once, from `NetworkManager` only, before the first wait: a
    // `NetworkManager` that gave its name up before the rule was in place
    // (it answered the read that took the list and left, or left between
    // the switch and the rule, or the #607 arm picked it without it
    // running) sent its owner change to nobody (#1718 re-review, LOW 2).
    // The first reading is judged before the answer, which changes nothing:
    // the rule changes only once the grace period is out.
    let mut ask_nm = from == LinkBackend::NetworkManager;
    loop {
        let next = match next_read(reading, nm.rule(from), from) {
            Ok(links) => return links,
            Err(next) => next,
        };
        // Nothing else is in flight here: the read has answered, and the
        // subscription is a stream, not a call (#1657).
        if std::mem::take(&mut ask_nm) {
            ask_about_nm(&nm_has_owner, &mut nm, &mut unanswered, grace).await;
        }
        let mut timer = match next {
            NextRead::OnTheBus => None,
            // A running networkd that manages nothing may start to without
            // changing hands (#1722).
            NextRead::Idle => Some(Instant::now() + NETWORKD_IDLE_RECHECK),
            NextRead::Undecided => Some(Instant::now() + recheck(undecided)),
            // The first interval, whatever came before.
            NextRead::Failed => Some(Instant::now() + recheck(0)),
        };
        // While the rule is not in, no owner change reaches the watch
        // (#1710). `NETWORKD_RECHECK` after the last read, or after the rule
        // went, whichever is later, it therefore reads networkd again if the
        // reading has no timer of its own (networkd not running: the
        // design's Q2 A), and otherwise, from `NetworkManager`, only asks
        // whether `NetworkManager` still has its name, and goes on asking
        // that often. A reading with a timer of its own keeps it: an idle or
        // undecided networkd is running, so reading all of it every 10 s
        // would only undo `NETWORKD_IDLE_RECHECK` and `NETWORKD_RECHECK_SLOW`
        // (the #1738 review, LOW-3).
        let mut without_rule: Option<Instant> = None;
        let mut woken = loop {
            let recheck_due = if owner_rule.is_installed()
                || (timer.is_some() && from != LinkBackend::NetworkManager)
            {
                None
            } else {
                Some(*without_rule.get_or_insert_with(|| Instant::now() + NETWORKD_RECHECK))
            };
            let due = [timer, nm.due(), recheck_due].into_iter().flatten().min();
            let sign = owner_rule.with_rule(next_owner_sign(&mut items));
            let sign = match due {
                Some(due) => match timeout_at(due, sign).await {
                    Ok(sign) => sign,
                    // The grace period is out. `NetworkManager` steps to
                    // `Gone` at the read below, after the question that read
                    // asks, if it asks (#1739).
                    Err(_) if nm.due().is_some_and(|until| until <= Instant::now()) => {
                        break Woken::NmGone;
                    }
                    Err(_) if timer.is_none_or(|at| at <= Instant::now()) => break Woken::Timer,
                    // The question alone, without the rule: the reading's
                    // own timer is later. Nothing else is in flight (#1657).
                    Err(_) => {
                        ask_about_nm(&nm_has_owner, &mut nm, &mut unanswered, grace).await;
                        without_rule = Some(Instant::now() + NETWORKD_RECHECK);
                        continue;
                    }
                },
                None => sign.await,
            };
            match sign {
                // networkd changing hands: read networkd.
                OwnerSign::NetworkdOwned => break Woken::Sign,
                // A hole, or the rule landing late (a hole too): read
                // networkd, and ask about `NetworkManager` (below).
                OwnerSign::Hole => break Woken::Hole,
                sign @ (OwnerSign::NmLost | OwnerSign::NmOwned)
                    if from == LinkBackend::NetworkManager =>
                {
                    let was = nm;
                    nm = nm.on_sign(sign, Instant::now(), grace);
                    say_nm_step(was, nm, grace);
                }
                // A networkd that has stopped is waited for on the bus,
                // like one a read found not running, and not read again on
                // the idle re-read's timer (#1722).
                OwnerSign::NetworkdLost if next == NextRead::Idle => timer = None,
                // The rule went: the next pass waits without it (#1710).
                OwnerSign::RuleOut
                | OwnerSign::NetworkdLost
                | OwnerSign::NmLost
                | OwnerSign::NmOwned => {}
            }
        };
        reading = loop {
            undecided = match (next, woken) {
                // networkd answered something other than "undecided", or is
                // not running; or the bus or the rule changed: whatever
                // networkd answers next starts a new count.
                (NextRead::OnTheBus | NextRead::Idle, _)
                | (_, Woken::Sign | Woken::Hole | Woken::NmGone) => 0,
                (NextRead::Undecided, Woken::Timer) => undecided.saturating_add(1),
                // A failed read says nothing about the links, so it neither
                // adds to the count of undecided readings nor ends it.
                (NextRead::Failed, Woken::Timer) => undecided,
            };
            // A loss of `NetworkManager`'s name inside a hole reached nobody,
            // so a hole (or the rule landing late) asks the bus whether it
            // still has its name before networkd is read (#1725 review, LOW
            // 3). While the rule is not in no hole comes, and no loss or
            // return either, so there every read asks instead (#1724; since
            // #1710 whether the rule never landed or went since), the one at
            // the end of a grace period included, which a return inside it
            // would otherwise not reach (the #1738 review, LOW-2). So does
            // every read after a question the bus left unanswered, which
            // says nothing either way (#1710), networkd's own owner change
            // and the end of a grace period included (the #1738 review,
            // NIT-1). The answer is in before the read goes out, so one call
            // is in flight at a time (#1657).
            let asks = woken == Woken::Hole || unanswered || !owner_rule.is_installed();
            if asks && from == LinkBackend::NetworkManager {
                ask_about_nm(&nm_has_owner, &mut nm, &mut unanswered, grace).await;
            }
            // At the end of a grace period, `NetworkManager` is gone unless
            // that question found it back, and is said gone only then: a
            // `NetworkManager` back inside the grace period whose return
            // reached nobody is said back within it, where until #1739 it
            // was said gone first and back a line later. With the rule in
            // and the last question answered nothing asks here, so the step
            // and its line come where they always did, before the read.
            if woken == Woken::NmGone && matches!(nm, NmName::Lost { .. }) {
                let was = nm;
                nm = NmName::Gone;
                say_nm_step(was, nm, grace);
            }
            match read_beside_nm(&read, &owner_rule, &mut items, &mut nm, grace).await {
                Ok(reading) => break reading,
                // A sign while the read was in flight dropped it: read
                // again, as after any sign.
                Err(again) => woken = again,
            }
        };
    }
}

/// Ask the bus whether `NetworkManager`'s name has an owner, for
/// [`takeover_reading`], and fold the answer into what the watch knows of
/// it (`nm`, [`NmName::after_asking`]) and whether the bus answered at all
/// (`unanswered`). Awaited alone: the caller has nothing else in flight
/// (#1657).
async fn ask_about_nm<FO>(
    nm_has_owner: &impl Fn() -> FO,
    nm: &mut NmName,
    unanswered: &mut bool,
    grace: Duration,
) where
    FO: Future<Output = Result<bool, hytte_bus::BusError>>,
{
    let answer = nm_has_owner().await;
    *unanswered = answer.is_err();
    let was = *nm;
    *nm = nm.after_asking(&answer, tokio::time::Instant::now(), grace);
    say_nm_step(was, *nm, grace);
}

/// What [`takeover_reading`] makes of `reading`, judged by the rule from
/// `rule` ([`takes_over`]; `from` is the watch's own backend, for the log):
/// the links to take over with, or what to wait for before the next read.
fn next_read(
    reading: Result<Vec<NetworkdLink>>,
    rule: LinkBackend,
    from: LinkBackend,
) -> Result<Vec<NetworkdLink>, NextRead> {
    match reading {
        Ok(links) => {
            let manages = networkd_manages(&links);
            if takes_over(rule, manages) {
                return Ok(links);
            }
            tracing::debug!(
                ?from,
                links = links.len(),
                ?manages,
                "networkd manages none of its links; keeping the link source"
            );
            match manages {
                Manages::NotYet => Err(NextRead::Undecided),
                Manages::No => Err(NextRead::Idle),
                // No rule this watch runs under keeps out a networkd that
                // manages a link; from networkd itself, which the watch
                // never runs from, there is nothing to read again for.
                Manages::Yes => Err(NextRead::OnTheBus),
            }
        }
        Err(e) if networkd_not_running(&e) => {
            tracing::debug!(?from, error = ?e, "networkd is not running");
            Err(NextRead::OnTheBus)
        }
        Err(e) => {
            tracing::debug!(
                ?from,
                error = ?e,
                "networkd did not answer; reading it again"
            );
            Err(NextRead::Failed)
        }
    }
}

/// [`takeover_reading`]'s next read of networkd: on its own while
/// `NetworkManager` holds its name or its grace period runs, and raced with
/// the subscription once it has stayed away for the grace period
/// ([`NmName::Gone`], #1718 re-review, S3).
///
/// That reading is judged by the rule from no source, which any answer
/// passes, so `NetworkManager` taking its name back while the read is in
/// flight has to reach `nm` before the reading is judged. Until the
/// re-review it did not: the read was awaited alone and judged before the
/// signs queued behind it, so an idle networkd took the list from a
/// `NetworkManager` that was back, and the stop watch's first read handed
/// it back: one bounce. Now the read goes on, and is judged by the rule
/// `nm` gives once it answers. A sign that arrives after the answer is
/// still too late for it.
///
/// networkd changing hands, or a hole, while that read is in flight drops
/// it, since what it answers may be stale: that is `Err` with what woke the
/// watch ([`Woken::Sign`], [`Woken::Hole`]), and the caller reads again at
/// once, as after any such sign, a hole asking about `NetworkManager` first
/// (#1710). The rule going changes nothing here: the read goes on. Only one
/// call is in flight at a time (#1657).
async fn read_beside_nm<H, S, R, F>(
    read: &R,
    owner_rule: &OwnerRule<H>,
    items: &mut S,
    nm: &mut NmName,
    grace: Duration,
) -> Result<Result<Vec<NetworkdLink>>, Woken>
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
    R: Fn() -> F,
    F: Future<Output = Result<Vec<NetworkdLink>>>,
{
    if *nm != NmName::Gone {
        return Ok(read().await);
    }
    let mut in_flight = std::pin::pin!(read());
    loop {
        tokio::select! {
            // A sign ready beside the answer is taken first.
            biased;
            sign = owner_rule.with_rule(next_owner_sign(items)) => match sign {
                sign @ (OwnerSign::NmLost | OwnerSign::NmOwned) => {
                    let was = *nm;
                    *nm = nm.on_sign(sign, tokio::time::Instant::now(), grace);
                    say_nm_step(was, *nm, grace);
                }
                OwnerSign::NetworkdLost | OwnerSign::RuleOut => {}
                OwnerSign::NetworkdOwned => return Err(Woken::Sign),
                OwnerSign::Hole => return Err(Woken::Hole),
            },
            reading = &mut in_flight => return Ok(reading),
        }
    }
}

/// What ended [`takeover_reading`]'s wait for its next read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Woken {
    /// networkd changed hands.
    Sign,
    /// A hole in the subscription, or the rule landing late: an owner
    /// change, networkd's or `NetworkManager`'s, may have gone missing
    /// (#1725 review, LOW 3).
    Hole,
    /// The re-check timer of an undecided, failed or idle reading, or, while
    /// the rule is not in, the one of a reading that has none (#1710).
    Timer,
    /// `NetworkManager` has stayed without its name for the grace period:
    /// [`NmName::Gone`] from the read this wakes, once the question that
    /// read asks, if it asks, has found no owner (#1739).
    NmGone,
}

/// What [`takeover_reading`] knows of `NetworkManager`'s bus name, from
/// [`LinkBackend::NetworkManager`] (#1718 review): whether the source it
/// keeps the list for is still there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NmName {
    /// It has its name, as far as the watch has seen: the bus said so once
    /// the watch's rule was in place, or could not say
    /// ([`Self::after_asking`]), or it has taken its name since.
    Held,
    /// It lost it, and the grace period runs until `until`: a
    /// `NetworkManager` being restarted is back before then.
    Lost { until: tokio::time::Instant },
    /// It has stayed without it for the grace period.
    Gone,
}

impl NmName {
    /// What the watch knows from the bus's `answer` to whether
    /// `NetworkManager`'s name has an owner, asked at `now`: once the watch's
    /// rule is in place (#1718 re-review, LOW 2), after a hole (#1725
    /// review), every [`NETWORKD_RECHECK`] and before every read while the
    /// rule is not in (#1724, #1710, the #1738 review), and before every
    /// read after a question the bus did not answer (#1710).
    ///
    /// - **An owner** means it holds its name, wherever the watch was: one
    ///   back inside a hole, or while the rule was out, is back, as for its
    ///   owner change (#1710; until then the watch asked only while it took
    ///   `NetworkManager` to hold its name, so one that came back unseen
    ///   during its grace period or after it was taken to be gone).
    /// - **No owner** starts the grace period at `now` from [`Self::Held`],
    ///   since when it left is not known: a `NetworkManager` being restarted
    ///   is back within it, as for a loss the watch sees. Anywhere else it
    ///   says nothing new: a grace period that runs still runs from the loss
    ///   the watch saw, and [`Self::Gone`] stays gone.
    /// - **A question the bus did not answer** leaves what the watch knew, as
    ///   it was before it asked: the caller asks again before its next read
    ///   of networkd, whatever wakes it, and the next owner change says
    ///   more.
    fn after_asking(
        self,
        answer: &Result<bool, hytte_bus::BusError>,
        now: tokio::time::Instant,
        grace: Duration,
    ) -> Self {
        match (self, answer) {
            (_, Ok(true)) => Self::Held,
            (Self::Held, Ok(false)) => Self::Lost { until: now + grace },
            (state, Ok(false)) => state,
            (state, Err(e)) => {
                tracing::debug!(
                    error = %e,
                    "networkd: could not ask whether NetworkManager has its bus name; keeping what \
                     the watch knows of it, and asking again before it next reads systemd-networkd"
                );
                state
            }
        }
    }

    /// The rule a reading of networkd is judged by ([`takes_over`]): from
    /// `NetworkManager`, that of no source once `NetworkManager` is gone,
    /// since there is nothing left to keep the list for.
    fn rule(self, from: LinkBackend) -> LinkBackend {
        if from == LinkBackend::NetworkManager && self == Self::Gone {
            LinkBackend::None
        } else {
            from
        }
    }

    /// When the grace period ends, while one runs.
    fn due(self) -> Option<tokio::time::Instant> {
        match self {
            Self::Lost { until } => Some(until),
            Self::Held | Self::Gone => None,
        }
    }

    /// Where `sign`, taken off the subscription at `now`, leaves what the
    /// watch knows. A second loss does not move the end of a grace period
    /// that runs; `NetworkManager` taking its name ends it, or undoes
    /// `Gone`.
    fn on_sign(self, sign: OwnerSign, now: tokio::time::Instant, grace: Duration) -> Self {
        match (self, sign) {
            (Self::Held, OwnerSign::NmLost) => Self::Lost { until: now + grace },
            (_, OwnerSign::NmOwned) => Self::Held,
            (state, _) => state,
        }
    }
}

/// Say one step of what [`takeover_reading`] knows of `NetworkManager`'s
/// name ([`NmName`]) that is worth saying.
fn say_nm_step(from: NmName, to: NmName, grace: Duration) {
    match (from, to) {
        (NmName::Held, NmName::Lost { .. }) => tracing::info!(
            ?grace,
            "networkd: NetworkManager has no bus name; reading systemd-networkd in place of it \
             unless it is back within the grace period"
        ),
        (NmName::Lost { .. }, NmName::Held) => tracing::info!(
            "networkd: NetworkManager is back within the grace period; keeping it as the link \
             source"
        ),
        (NmName::Lost { .. }, NmName::Gone) => tracing::info!(
            "networkd: NetworkManager has stayed without its bus name for the grace period; \
             sourcing the link list from systemd-networkd as soon as it answers"
        ),
        (NmName::Gone, NmName::Held) => tracing::info!(
            "networkd: NetworkManager is back; keeping it as the link source until \
             systemd-networkd manages a link"
        ),
        _ => {}
    }
}

/// What [`takeover_reading`] waits for before it reads networkd again, from
/// what the last read said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NextRead {
    /// The next sign from the bus, and no timer: networkd is not running.
    OnTheBus,
    /// The bus or [`NETWORKD_IDLE_RECHECK`], until networkd loses its name:
    /// networkd answered and manages nothing ([`Manages::No`]), and may
    /// start to without changing hands (#1722). Until #1722 this waited for
    /// the bus alone, as [`Self::OnTheBus`] does.
    Idle,
    /// The bus or a timer that backs off ([`recheck_after`]): networkd
    /// answered with a link undecided and none managed ([`Manages::NotYet`]).
    Undecided,
    /// The bus or the first timer ([`NETWORKD_RECHECK`]), always: the read
    /// failed for a reason other than networkd not running.
    Failed,
}

/// Whether a reading networkd answered makes it the link source in place of
/// `from` (#1680): the start-up probe's own test for that verdict, applied to
/// what [`networkd_manages`] says of the reading, which is what the probe
/// applies it to as well (#1688).
///
/// - From [`LinkBackend::NetworkManager`], networkd must manage a link
///   ([`Manages::Yes`]). That is the probe's first arm, and the conservative
///   test: `NetworkManager` is answering, and a networkd that manages nothing
///   is not worth switching a working source for. A networkd that is
///   installed and idle on a `NetworkManager` box lists the kernel's links,
///   `lo` among them, each `unmanaged`; until #1688 this tested "lists a
///   link", which that networkd passed.
/// - From [`LinkBackend::None`], any answer: there is no `NetworkManager`,
///   and the probe picks networkd then even when it manages nothing, so that
///   its `listen` loop picks the links up as they enrol. The session has no
///   reading to lose.
/// - From [`LinkBackend::Networkd`] there is nothing to take over.
fn takes_over(from: LinkBackend, manages: Manages) -> bool {
    match from {
        LinkBackend::NetworkManager => manages == Manages::Yes,
        LinkBackend::None => true,
        LinkBackend::Networkd => false,
    }
}

/// Switch the link source to networkd with the reading that decided it
/// (#1680). The caller has already stopped the old source.
fn take_over(
    from: LinkBackend,
    links: Vec<NetworkdLink>,
    links_out: &Mutable<Vec<Link>>,
    primary_out: &Mutable<Option<Link>>,
    source_out: &Mutable<LinkSource>,
) {
    tracing::info!(
        ?from,
        links = links.len(),
        "networkd: systemd-networkd is running; sourcing the link list from it from now on"
    );
    publish(links, links_out, primary_out, source_out);
}

/// The bus's `NameOwnerChanged`, every name, filtered in code by
/// [`owner_sign`]. `bluetooth` and `wifi` watch their daemons the same way.
fn name_owner_changed() -> hytte_bus::SignalSubscription {
    signals(BusKind::System, "org.freedesktop.DBus")
        .at_path("/org/freedesktop/DBus")
        .iface("org.freedesktop.DBus")
        .signal("NameOwnerChanged")
        .start()
}

/// The `NameOwnerChanged` subscription of the two watches here
/// ([`takeover_reading`], [`fallback_reading`]), with the wait for its
/// match rule bounded by [`NETWORKD_RECHECK`] (#1713 review, LOW-3), and
/// what the watch knows of that rule: whether it is in now, and whether it
/// has ever been (#1710).
///
/// Each watch waits for the rule before its first question
/// ([`subscribe_then_snapshot`], #1551). Until #1713's review that wait had
/// no deadline, so on a bus that refused the rule neither watch ever asked:
/// a networkd that stopped was never replaced, one already gone was never
/// noticed, and nothing said so. Past the deadline the question now goes
/// out without the rule, with one `warn!`.
///
/// While the rule is not in, an owner change reaches nobody. That is so
/// before it first lands, and again from the moment a reconnect of the
/// shell's own connection costs it until the bus installs it on the new
/// connection, which a bus past its match-rule quota, or a policy, may
/// refuse for good (#1710). So each watch waits for the rule's own moves
/// beside its signs ([`Self::with_rule`]), and reads [`Self::is_installed`]
/// to pick its wait:
///
/// - **A first landing, late, is a hole** ([`OwnerSign::Hole`]), read as a
///   `Resubscribed` marker is, since `hytte-bus` sends no marker for a first
///   subscription however late it is.
/// - **The rule going is [`OwnerSign::RuleOut`]**, which changes no step: it
///   only makes the watch pick its wait for a bus that tells it nothing.
///   While networkd runs, the stop watch then asks the bus for its owner
///   every [`NETWORKD_RECHECK`] instead of waiting for a loss that cannot
///   reach it, and while neither daemon runs it asks for both owners that
///   often (the #1738 review, LOW-1; [`fallback_reading`]). The takeover
///   watch reads a networkd that is not running that often, and from
///   `NetworkManager` asks that often whether `NetworkManager` still has its
///   name ([`takeover_reading`]). The loss itself sends nothing: on an
///   ordinary reconnect the rule is back well inside the first interval.
/// - **The rule coming back after a loss ends nothing of its own.**
///   `hytte-bus` queues a `Resubscribed` marker ahead of every rebuild of a
///   rule that was in, so the marker is waiting by the time the rule reads
///   as in again, and the marker is the hole.
///
/// Until #1710 the watch kept what it knew of the rule in one flag that only
/// ever went from "not in" to "in", since `hytte-bus` said only when the rule
/// landed, and this doc said the bus's later rebuilds of the rule come with
/// a marker. They do only once a rebuild lands. So a rule lost on a
/// reconnect and refused on the new connection still counted as in: no
/// marker came and no timer ran, and a networkd that stopped then, or a
/// `NetworkManager` that gave its name up, was not seen for the session.
///
/// `listen`'s verdict moves the stop watch whether the rule is in or not
/// (#1726), since that comes from the poll and the watch asks the bus about
/// `NetworkManager` itself rather than following its name.
struct OwnerRule<H> {
    sub: H,
    /// Which watch this is, for the log lines.
    watch: &'static str,
    /// Whether the bus has installed the rule at least once, as far as the
    /// watch has seen: by the deadline, or since ([`Self::with_rule`]). Only
    /// a first landing is a hole of its own; every later one comes behind a
    /// marker (#1710).
    landed: std::sync::atomic::AtomicBool,
}

impl<H: RuleWatch> OwnerRule<H> {
    fn new(sub: H, watch: &'static str) -> Self {
        Self {
            sub,
            watch,
            landed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the rule is in now ([`RuleWatch::is_subscribed`]): read, not
    /// latched, so a rule a reconnect cost reads as out until the bus has
    /// installed it again (#1710).
    fn is_installed(&self) -> bool {
        self.sub.is_subscribed()
    }

    /// Wait for `next`, the next sign off the subscription, and for the
    /// rule's own moves beside it:
    ///
    /// - before the rule has first landed, for it to land:
    ///   [`OwnerSign::Hole`] if it does first;
    /// - while it is in, for it to go: [`OwnerSign::RuleOut`] if it does
    ///   first (#1710);
    /// - while it is out after a loss, for it to come back, which ends
    ///   nothing: the wait goes on for `next`, now with the rule in, and the
    ///   `Resubscribed` marker queued ahead of the rule's return is the sign
    ///   that ends it.
    ///
    /// It waits for the rule to go only while the rule reads as in, and for
    /// it to come back only while it reads as out. Both waits read the state
    /// rather than an edge, so a loop that calls this on every pass arms
    /// neither while it would resolve at once, and does not spin for the
    /// length of an outage (the "In a loop" rule of
    /// [`SignalSubscription::unsubscribed`](hytte_bus::SignalSubscription::unsubscribed)).
    /// A loss and a return that both land while nothing polls this are
    /// missed, and cost nothing: the return's marker is a hole.
    async fn with_rule(&self, next: impl Future<Output = OwnerSign>) -> OwnerSign {
        use std::sync::atomic::Ordering::Relaxed;
        let mut next = std::pin::pin!(next);
        if !self.landed.load(Relaxed) {
            return tokio::select! {
                biased;
                () = self.sub.subscribed() => {
                    self.landed.store(true, Relaxed);
                    tracing::info!(
                        watch = self.watch,
                        "networkd: the bus has installed the NameOwnerChanged rule late; asking \
                         again, since an owner change before it reached nobody"
                    );
                    OwnerSign::Hole
                }
                got = &mut next => got,
            };
        }
        loop {
            if self.sub.is_subscribed() {
                return tokio::select! {
                    // The loss first: a sign still queued from before it is
                    // taken in the wait without the rule.
                    biased;
                    () = self.sub.unsubscribed() => {
                        tracing::debug!(
                            watch = self.watch,
                            every = ?NETWORKD_RECHECK,
                            "networkd: the bus has lost the NameOwnerChanged rule; the watch \
                             falls back to its timers until it is back"
                        );
                        OwnerSign::RuleOut
                    }
                    got = &mut next => got,
                };
            }
            tokio::select! {
                biased;
                () = self.sub.subscribed() => tracing::debug!(
                    watch = self.watch,
                    "networkd: the bus has installed the NameOwnerChanged rule again; its \
                     marker reads what the watch missed"
                ),
                got = &mut next => return got,
            }
        }
    }
}

impl<H: Handshake> Handshake for OwnerRule<H> {
    /// The rule, or [`NETWORKD_RECHECK`], whichever comes first.
    async fn subscribed(&self) {
        if tokio::time::timeout(NETWORKD_RECHECK, self.sub.subscribed())
            .await
            .is_ok()
        {
            self.landed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        } else {
            tracing::warn!(
                watch = self.watch,
                deadline = ?NETWORKD_RECHECK,
                "networkd: the bus has not installed the NameOwnerChanged rule; asking \
                 without it, and going on watching for it"
            );
        }
    }
}

// ── A networkd that stops mid-session (#1688) ────────────────────────────────

/// How long networkd's name must stay without an owner before
/// [`until_networkd_stops`] reads `NetworkManager` to take networkd's place
/// (#1688): long enough that a networkd being restarted is back first, so
/// the panel does not move to `NetworkManager` and back for it.
///
/// A restart leaves the name without an owner from networkd's exit until the
/// new networkd's event loop first runs and sends the `RequestName` it queued
/// while setting up (`manager_connect_bus`,
/// `src/network/networkd-manager.c:108-131`, from `manager_setup` at `:627`).
/// That is after it has parsed its configuration and enumerated the kernel's
/// links (`run`, `src/network/networkd.c:95-125`; systemd 262.2). Each way
/// networkd is restarted is one restart, with no wait of its own:
///
/// - by hand, `systemctl restart systemd-networkd`;
/// - by systemd after a crash: the shipped unit has `Restart=on-failure` and
///   `RestartSec=0` (`units/systemd-networkd.service.in`);
/// - by `nixos-rebuild switch`, when networkd's unit, `networkd.conf` or a
///   `.netdev` or `.link` file changed (`restartTriggers`): `NixOS` sets
///   `stopIfChanged = false` on the service
///   (`nixos/modules/system/boot/networkd.nix`), so the switch restarts it
///   in one job instead of stopping it before activation and starting it
///   after. A changed `.network` file reloads it (`reloadTriggers`), and the
///   name does not move at all.
///
/// So the gap is networkd's own exit and start-up: well under a second, and
/// a few seconds when the restart waits for a unit networkd is ordered after
/// (`After=systemd-udevd.service`) restarting in the same switch, or the
/// kernel has a large routing table to enumerate. Ten seconds is more than
/// ten times the first and leaves room for the second.
///
/// The cost is on a real stop: networkd's last links stay in the panel,
/// marked unanswered, for those ten seconds before `NetworkManager`'s replace
/// them, where until #1688 they stayed for the rest of the session. [`listen`]'s
/// 5 s poll has marked them unanswered by then, since ten seconds always
/// hold one of its polls. A restart that takes longer than the grace costs one round
/// trip, to `NetworkManager` and back to networkd once it manages a link
/// ([`until_networkd_takes_over`]), and that cannot repeat unless networkd
/// stops again.
///
/// The takeover watch gives a `NetworkManager` that has the list the same
/// grace period before it reads networkd in its place (#1718 review,
/// [`NmName`]): `systemctl restart NetworkManager` leaves its name unowned
/// for the same kind of gap.
const NETWORKD_STOP_GRACE: Duration = Duration::from_secs(10);

/// Run `source`, networkd's own publisher (the seed and the `listen` loop),
/// until `NetworkManager` answers in networkd's place, and return why and
/// `NetworkManager`'s reading (#1688): networkd has stopped, or
/// `NetworkManager` has started, or holds its name, while networkd manages
/// none of its links. See the module doc's "A networkd that stops
/// mid-session", "A `NetworkManager` that starts beside a networkd that
/// manages nothing" and "A networkd that stops managing its links".
///
/// `verdict` is what `source`'s readings say networkd manages, sent only
/// when it changes ([`send_verdict`], #1726). `source` runs [`beside`] the
/// watch, and is dropped before the caller publishes `NetworkManager`'s
/// reading ([`fall_back`]).
async fn until_networkd_stops(
    verdict: tokio::sync::watch::Receiver<Manages>,
    source: impl Future<Output = ()>,
) -> (Handover, Vec<Link>) {
    let fallback = fallback_reading(
        || {
            let sub = name_owner_changed();
            let items = sub.items();
            (sub, items)
        },
        networkd_has_owner,
        networkmanager_has_owner,
        verdict,
        read_networkd_links,
        crate::networkd_nm::read_links,
        NETWORKD_STOP_GRACE,
    );
    beside(fallback, source, LinkBackend::Networkd).await
}

/// Why [`fallback_reading`] hands the link list to `NetworkManager`, for
/// the line [`fall_back`] says it with (#1688).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Handover {
    /// networkd has had no owner for the grace period.
    Stopped,
    /// networkd runs and manages none of its links, beside a
    /// `NetworkManager` that took its name (#1688) or holds it (#1724).
    ManagesNothing,
}

/// [`until_networkd_stops`]'s watch, with the subscription, the two owner
/// questions, the verdicts of `listen`'s poll, the reads of networkd and of
/// `NetworkManager` and the grace period injected, so a test can record the
/// order and drive it without a bus under paused time.
///
/// Subscribes (`subscribe`, which takes the receiver too), waits for the bus
/// to have the match rule, then reads networkd's links (`read_networkd`),
/// in that order ([`subscribe_then_snapshot`], #1551), and judges that
/// reading as a check does ([`Fallback::after_checking`]). A networkd that
/// stopped before the rule was in place is caught by that read, which finds
/// it not running; a `NetworkManager` that is running already beside a
/// networkd that manages nothing, because it took its name before the rule
/// was in place or ran all along beside an inconclusive probe, is read and
/// takes the list. Until the #1718 review (LOW-3) the watch asked only
/// whether networkd's name had an owner (`has_owner`) here, and such a
/// `NetworkManager` waited for its next start. From there it follows networkd's name and `NetworkManager`'s
/// through `NameOwnerChanged`, a step at a time ([`Fallback`]):
///
/// - while networkd has its name it waits for it to lose it, for
///   `NetworkManager` to take its own, or for a `verdict` from `listen`'s
///   poll that networkd no longer manages a link ([`wait_running`]), since
///   a networkd that runs can stop managing its links without changing
///   hands (#1724, #1726). On each change of that verdict that is not a
///   return to [`Manages::Yes`], undecided or not, it asks the bus whether
///   `NetworkManager`'s name has an owner (`nm_has_owner`) and, unless the
///   bus answers that it has none, checks networkd as below;
/// - `NetworkManager` taking its name while networkd has its own reads
///   networkd's links (`read_networkd`): one networkd manages keeps networkd
///   the source; none, and none undecided, reads `NetworkManager`; an
///   undecided one reads networkd again after [`recheck_after`], or on a
///   sign, and is read as none managed after
///   [`NETWORKD_RECHECK_FAST_TRIES`] such re-reads
///   ([`Fallback::after_checking`]); `NetworkManager` losing its name
///   meanwhile ends the check;
/// - once networkd has lost its name, it waits `grace` for it to come back,
///   and reads `NetworkManager` (`read_nm`) only if it has not;
/// - that reading, if `NetworkManager` answers, is what it returns, with
///   which of the two led to it ([`Handover`]);
/// - if `NetworkManager` is not running it waits for either name to gain an
///   owner, with no timer while the rule is in; if it failed to answer it
///   reads it again after [`NETWORKD_RECHECK`], or sooner on a sign;
/// - networkd gaining its name back at any step after the loss reads its
///   links, as for `NetworkManager` starting (#1718 review): one that
///   manages a link puts the watch back to waiting for a loss, and a later
///   loss starts a new grace period;
/// - a marker (`Resubscribed`, `Lagged`) is a hole an owner change may have
///   fallen into. Wherever the watch is, it reads networkd's links, as a
///   check does: the read answers whether networkd has an owner, a networkd
///   that came back inside the hole is read like any networkd that came
///   back, and a `NetworkManager` that started inside it is read if
///   networkd manages nothing (#1718 review, LOW-3; its re-review, LOW 1,
///   for a hole while networkd is away, which asked only for its owner
///   before). A networkd still away then starts a new grace period, since
///   when it stopped is no longer known;
/// - while the rule is not in (on a bus that has not installed it, #1713
///   review, LOW-3; or since a reconnect cost it and the bus refused it on
///   the new connection, #1710), a running networkd's owner is asked again
///   every [`NETWORKD_RECHECK`], since its loss cannot reach the watch; the
///   first read goes out after [`NETWORKD_RECHECK`] on a rule that has not
///   landed, and a rule that lands late is a hole ([`OwnerRule`]). A
///   networkd that stops is then replaced up to [`NETWORKD_RECHECK`] later
///   than with the rule in, since the grace period starts at the question
///   that finds it gone. A `NetworkManager` that starts cannot reach the
///   watch either, so beside a networkd that the poll last found managing no
///   link each such question goes on to the one a verdict asks, and to its
///   check (#1710); until then such a `NetworkManager` was not seen unless
///   networkd stopped or the poll's verdict next changed away from `Yes`. A
///   verdict moves the watch whether the rule is in or not, since its
///   question needs no sign. Without the rule, networkd coming back reaches
///   the watch no more than its loss does, so the end of a grace period, and
///   of the wait after a failed read of `NetworkManager`, first asks whether
///   networkd has its name back, and reads it if it has rather than hand the
///   list over (the #1738 review, LOW-2); and with neither daemon running
///   the watch asks for both owners every [`NETWORKD_RECHECK`], and takes
///   the poll's verdict, which only a networkd that is back sends, as
///   `Running` does (the #1738 review, LOW-1; before it this step followed
///   nothing until the rule was back, where a lost rule that still read as
///   in left the watch in `Running`, moved by that verdict). So does each
///   step a question on the timer leads to: the grace period, the wait
///   after a failed read of `NetworkManager`, and the one after a question
///   the bus left unanswered (#1739; until then a networkd back managing
///   nothing beside a running `NetworkManager` waited there for the step's
///   timer, up to 10 s). The loss of the rule asks nothing itself, and
///   moves no step: only the waits of `Running` and `NmAbsent` change, to
///   their timers ([`OwnerSign::RuleOut`]), and the three steps pick their
///   wait when they start ([`sign_or_verdict`]). ([`OwnerRule`] says what a
///   watch can and cannot see without the rule.)
///
/// Only one call is in flight at a time: each read races the next sign, and
/// a sign that ends it drops the read before anything else is sent (#1657).
/// The question about `NetworkManager`'s name is awaited alone, after the
/// wait the verdict ended and before the check it decides, and so are the
/// questions on a timer, after the wait the timer ended.
async fn fallback_reading<H, S, A, FA, NA, FNA, RN, FRN, R, FR, T>(
    subscribe: impl FnOnce() -> (H, S),
    has_owner: A,
    nm_has_owner: NA,
    mut verdict: tokio::sync::watch::Receiver<Manages>,
    read_networkd: RN,
    read_nm: R,
    grace: Duration,
) -> (Handover, T)
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
    A: Fn() -> FA,
    FA: Future<Output = Result<bool, hytte_bus::BusError>>,
    NA: Fn() -> FNA,
    FNA: Future<Output = Result<bool, hytte_bus::BusError>>,
    RN: Fn() -> FRN,
    FRN: Future<Output = Result<Vec<NetworkdLink>>>,
    R: Fn() -> FR,
    FR: Future<Output = Result<T, hytte_bus::BusError>>,
{
    use tokio::time::{Instant, timeout, timeout_at};

    // The handle has to outlive the loop: its stream ends when the last
    // handle goes.
    let ((owner_rule, mut items), reading) = subscribe_then_snapshot(
        || {
            let (sub, items) = subscribe();
            (
                OwnerRule::new(sub, "the watch for systemd-networkd stopping"),
                items,
            )
        },
        &read_networkd,
    )
    .await;
    // The first reading is judged as a check is (#1718 review, LOW-3): the
    // read answers whether networkd has an owner too, and a
    // `NetworkManager` that is running already beside a networkd that
    // manages nothing (one that started between the probe and the rule, or
    // ran all along beside an inconclusive probe) is read and takes the
    // list.
    let first = Fallback::CheckNetworkd { undecided: 0 };
    let mut state = Fallback::after_checking(&reading, 0, Instant::now(), grace);
    // Until a sign or a verdict moves the watch, its reads are start-up's
    // own, made whether or not anything changed: what they find on a
    // healthy host is said at `debug!`, not as a fallback step (#1718
    // re-review).
    let mut starting = true;
    // Whether the check the watch is in was begun by a verdict (#1726): its
    // "keep" is then said at `debug!`, since a blip that checks and finds
    // nothing new is not a step worth an `info!` line.
    let mut verdict_check = false;
    say_fallback_step(first, state, None, grace, starting, verdict_check);
    mark_verdict_seen_on_stop(&mut verdict, first, state);
    // A running `NetworkManager` that keeps failing to answer is read again
    // every 10 s, and said once, not every time (#1713 review), on a latch
    // per read (#1718 review).
    let mut nm_failing = NmFailing::new();
    loop {
        let moved = match state {
            Fallback::Ask => {
                let next = Fallback::after_asking(&has_owner().await, Instant::now(), grace);
                // Without the rule a `NetworkManager` that starts reaches
                // nobody either. Beside a networkd that the poll last found
                // managing no link, the timer therefore goes on to the
                // question a verdict asks, and to its check (#1710, from the
                // #1718 review: until then such a `NetworkManager` was seen
                // only once networkd stopped or the verdict changed). A
                // verdict the watch had not seen yet is taken with it, since
                // this is the question it would ask.
                if next == Fallback::Running
                    && !owner_rule.is_installed()
                    && *verdict.borrow_and_update() != Manages::Yes
                {
                    Moved::Verdict
                } else {
                    Moved::To(next)
                }
            }
            // No rule (not in yet, #1713 review, LOW-3; or lost since on a
            // reconnect, #1710), so no owner change reaches the watch: a
            // step whose wait counts on one asks the bus on a timer instead
            // (`Fallback::takes_rule_out`). While networkd runs, that is
            // whether networkd still has its name (`Ask`). While neither
            // daemon runs, it is whether either has taken its own
            // (`ask_whether_back`), and `listen`'s verdict, which only a
            // networkd that is back and answering sends, moves the watch as
            // it moves `Running` (the #1738 review, LOW-1: from #1710 as
            // first built `NmAbsent` followed nothing until the rule was
            // back). With the rule in, its going ends the wait below
            // (`OwnerSign::RuleOut`), and the step comes back here.
            Fallback::Running | Fallback::NmAbsent if !owner_rule.is_installed() => {
                let wait = wait_running(&mut items, &owner_rule, &mut verdict, state);
                match timeout(NETWORKD_RECHECK, wait).await {
                    Ok(moved) => moved,
                    Err(_) if state == Fallback::Running => Moved::To(Fallback::Ask),
                    Err(_) => ask_whether_back(&has_owner, Some(&nm_has_owner), state).await,
                }
            }
            Fallback::Running => wait_running(&mut items, &owner_rule, &mut verdict, state).await,
            Fallback::NmAbsent => Moved::Sign(next_sign(&mut items, &owner_rule, state).await),
            // These three wait on a timer of their own, and while the rule
            // is not in, they take `listen`'s verdict too (#1739,
            // `sign_or_verdict`): a networkd that is back answers the poll
            // before anything else says so. (`Stopped` is entered with the
            // verdict marked seen, so only one sent after the question or
            // read that found networkd gone moves it, #1740 review.)
            Fallback::Unsure => {
                let wait = sign_or_verdict(&mut items, &owner_rule, &mut verdict, state);
                timeout(NETWORKD_RECHECK, wait)
                    .await
                    .unwrap_or(Moved::To(Fallback::Ask))
            }
            Fallback::Stopped { until } | Fallback::NmFailed { until } => {
                let wait = sign_or_verdict(&mut items, &owner_rule, &mut verdict, state);
                match timeout_at(until, wait).await {
                    Ok(moved) => moved,
                    // No rule, so a networkd back meanwhile reached nobody:
                    // ask before `NetworkManager` is read in its place, so
                    // that a restart a question on the timer caught in its
                    // gap is not handed over and back (the #1738 review,
                    // LOW-2). One question per such read.
                    Err(_) if !owner_rule.is_installed() => {
                        ask_whether_back(&has_owner, None::<&NA>, Fallback::ReadNm).await
                    }
                    Err(_) => Moved::To(Fallback::ReadNm),
                }
            }
            Fallback::RecheckNetworkd { until, undecided } => {
                timeout_at(until, next_sign(&mut items, &owner_rule, state))
                    .await
                    .map_or(
                        Moved::To(Fallback::CheckNetworkd { undecided }),
                        Moved::Sign,
                    )
            }
            Fallback::CheckNetworkd { undecided } => {
                tokio::select! {
                    reading = read_networkd() => Moved::To(
                        Fallback::after_checking(&reading, undecided, Instant::now(), grace),
                    ),
                    sign = next_sign(&mut items, &owner_rule, state) => Moved::Sign(sign),
                }
            }
            Fallback::ReadNm | Fallback::ReadNmForIdle => {
                match read_nm_or_sign(state, &read_nm, &mut items, &owner_rule, &mut nm_failing)
                    .await
                {
                    Ok(handover) => return handover,
                    Err(moved) => moved,
                }
            }
        };
        // A sign or a verdict ends start-up's own reads. The rule going does
        // not: it says nothing about either daemon (#1710).
        starting &= matches!(moved, Moved::To(_) | Moved::Sign(OwnerSign::RuleOut));
        verdict_check = matches!(moved, Moved::Verdict) || (verdict_check && state.takes_nm_loss());
        let (next, sign) = match moved {
            Moved::Sign(sign) => (state.on_sign(sign, Instant::now(), grace), Some(sign)),
            Moved::To(next) => (next, None),
            // `listen`'s poll found networkd managing no link, undecided or
            // not (#1726). The question is awaited alone: the wait the
            // verdict ended is over, and the check it decides has not
            // started (#1657).
            Moved::Verdict => (Fallback::after_the_verdict(&nm_has_owner().await), None),
        };
        if next == Fallback::Running {
            // networkd is the source again (back, or kept beside a
            // `NetworkManager` that started): `NetworkManager` is not read
            // until something else happens, and a failure then is a new
            // one, said again.
            nm_failing = NmFailing::new();
        }
        say_fallback_step(state, next, sign, grace, starting, verdict_check);
        mark_verdict_seen_on_stop(&mut verdict, state, next);
        state = next;
    }
}

/// [`fallback_reading`]'s read of `NetworkManager` from `state`
/// ([`Fallback::ReadNm`] or [`Fallback::ReadNmForIdle`]), raced with the
/// next sign (#1657): the reading and why it is handed over if
/// `NetworkManager` answers, or what moves the watch on.
async fn read_nm_or_sign<H, S, R, FR, T>(
    state: Fallback,
    read_nm: &R,
    items: &mut S,
    rule: &OwnerRule<H>,
    nm_failing: &mut NmFailing,
) -> Result<(Handover, T), Moved>
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
    R: Fn() -> FR,
    FR: Future<Output = Result<T, hytte_bus::BusError>>,
{
    tokio::select! {
        reading = read_nm() => match reading {
            Ok(reading) => {
                if matches!(nm_failing.of(state).record(true), retry::Report::Recovered) {
                    tracing::info!("networkd: NetworkManager answers again");
                }
                let handover = if state == Fallback::ReadNmForIdle {
                    Handover::ManagesNothing
                } else {
                    Handover::Stopped
                };
                Ok((handover, reading))
            }
            Err(e) => {
                let next = state.after_failed_read(&e, tokio::time::Instant::now());
                say_failed_read(&e, next, nm_failing);
                Err(Moved::To(next))
            }
        },
        sign = next_sign(items, rule, state) => Err(Moved::Sign(sign)),
    }
}

/// [`fallback_reading`]'s wait at `state`: while networkd runs
/// ([`Fallback::Running`]), and, on a bus without the watch's rule, while
/// neither daemon runs ([`Fallback::NmAbsent`], the #1738 review, LOW-1)
/// and at the three steps a question on the timer leads to
/// ([`sign_or_verdict`], #1739): for the next sign, or for `listen`'s poll
/// to find networkd managing no link ([`Moved::Verdict`], #1726), whichever
/// comes first. A sign ready beside the verdict is taken first: networkd
/// losing its name, or a hole, says more than the poll, and the verdict
/// stays unseen for the next wait.
///
/// From `NmAbsent`, [`Fallback::Stopped`] or [`Fallback::NmFailed`] a
/// verdict is a networkd that answered the poll, and from
/// [`Fallback::Unsure`] one that runs: the poll sends one only on a reading
/// networkd answered. It need not still be so: a verdict that changed
/// before a check's read found networkd gone is marked seen on the step
/// into `Stopped`, but one sent during the step's own wait can be a
/// networkd that has gone again, and the question and the check it leads to
/// are what decide (#1740 review).
/// Without the rule, nothing else says so but the step's timer, so the
/// verdict moves the watch there as it moves `Running`, and no later than
/// it moved a `Running` that never saw networkd go (the review's R1, and
/// #1739's R5 to R7: until #1710 a lost rule still read as in, so the watch
/// stayed in `Running`, and this verdict handed the list over).
///
/// Nothing here is a call, so nothing is in flight while it waits (#1657):
/// the subscription is a stream and the verdict a channel `listen` fills.
async fn wait_running<H, S>(
    items: &mut S,
    rule: &OwnerRule<H>,
    verdict: &mut tokio::sync::watch::Receiver<Manages>,
    state: Fallback,
) -> Moved
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
{
    tokio::select! {
        biased;
        sign = next_sign(items, rule, state) => Moved::Sign(sign),
        () = stops_managing(verdict) => Moved::Verdict,
    }
}

/// [`fallback_reading`]'s wait at a step with a timer of its own: [`Fallback::Stopped`] and
/// [`Fallback::NmFailed`], once a question or a read finds networkd gone, and
/// [`Fallback::Unsure`], once the bus leaves one unanswered (#1739). The
/// caller runs the timer. A verdict is only news if it was sent after what
/// led to the step: `Stopped` is entered with the verdict marked seen
/// (#1740 review).
///
/// - **With the rule in** it waits for the next sign alone, as these steps
///   always have: networkd coming back is its owner change, so the verdict
///   waits for the step to end, unseen ([`stops_managing`]).
/// - **Without it** it is [`wait_running`]: a networkd back in a restart
///   gap that the question caught reaches nobody, but it answers the poll,
///   so a verdict that it manages no link moves the watch as it moves
///   [`Fallback::NmAbsent`]. Until #1739 these steps took no verdict
///   without the rule, so a networkd back managing nothing beside a running
///   `NetworkManager` waited for the step's timer: the end of the grace
///   period, or the 10 s after a failed read or an unanswered question,
///   up to 10 s later than before #1738, where a lost rule still read as
///   in, the watch never left `Running`, and that verdict handed the list
///   over at once.
///
/// Which of the two is decided when the wait starts. A rule that goes
/// while the step waits changes nothing until the step's timer ends it,
/// which is when the step ended before #1738 too.
async fn sign_or_verdict<H, S>(
    items: &mut S,
    rule: &OwnerRule<H>,
    verdict: &mut tokio::sync::watch::Receiver<Manages>,
    state: Fallback,
) -> Moved
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
{
    if rule.is_installed() {
        Moved::Sign(next_sign(items, rule, state).await)
    } else {
        wait_running(items, rule, verdict, state).await
    }
}

/// [`fallback_reading`]'s questions on a timer while its rule is not in, at
/// a step that waits for a daemon to take its name, since neither one's
/// owner change reaches the watch then (the #1738 review, LOW-1 and LOW-2):
/// whether networkd has its name back, and, if it has not and
/// `nm_has_owner` is given ([`Fallback::NmAbsent`]), whether
/// `NetworkManager` has taken its own. An owner is the sign its owner
/// change would have been ([`OwnerSign::NetworkdOwned`],
/// [`OwnerSign::NmOwned`]), which the step takes as one
/// ([`Fallback::on_sign`]): networkd back is read, and a `NetworkManager`
/// that started is read. No owner, or a question the bus did not answer,
/// which says nothing, moves the watch to `otherwise`, where it would have
/// gone without the question; one about networkd the bus did not answer is
/// not followed by the second. Each is awaited alone (#1657).
async fn ask_whether_back<A, FA, NA, FNA>(
    has_owner: &A,
    nm_has_owner: Option<&NA>,
    otherwise: Fallback,
) -> Moved
where
    A: Fn() -> FA,
    FA: Future<Output = Result<bool, hytte_bus::BusError>>,
    NA: Fn() -> FNA,
    FNA: Future<Output = Result<bool, hytte_bus::BusError>>,
{
    match has_owner().await {
        Ok(true) => return Moved::Sign(OwnerSign::NetworkdOwned),
        Ok(false) => {
            if let Some(ask) = nm_has_owner
                && matches!(ask().await, Ok(true))
            {
                return Moved::Sign(OwnerSign::NmOwned);
            }
        }
        Err(_) => {}
    }
    Moved::To(otherwise)
}

/// Resolve once `verdict` holds a change the watch has not seen to
/// anything but [`Manages::Yes`] (#1726): `listen`'s poll found networkd
/// managing no link, whether none is undecided ([`Manages::No`]) or one is
/// ([`Manages::NotYet`]). The check this leads to is what decides, and it
/// does not switch on an undecided reading ([`Fallback::after_checking`]).
///
/// Edge, not level: the poll sends its verdict only when it changes
/// ([`send_verdict`]), and each change is seen once, so a verdict a check
/// has since answered moves nothing more until the poll's verdict changes
/// again. A change from `NotYet` to `No`, or back, is one, and checks
/// again: a check that kept networkd on a managed link the poll then finds
/// let go is followed by one that hands the list over. One sent while the
/// watch was elsewhere waits for it here, so a change between a check's
/// read and its return to [`Fallback::Running`] is not lost, nor is one
/// that follows a return to `Yes` the watch did not see. A return to `Yes`
/// passes, and the channel holds only the latest, so a verdict the poll has
/// already taken back to `Yes` is not seen at all. A channel whose sender
/// is gone never resolves.
async fn stops_managing(verdict: &mut tokio::sync::watch::Receiver<Manages>) {
    loop {
        if verdict.changed().await.is_err() {
            return std::future::pending().await;
        }
        if *verdict.borrow_and_update() != Manages::Yes {
            return;
        }
    }
}

/// The latches that say a running `NetworkManager` that keeps failing to
/// answer [`fallback_reading`]'s reads once (#1713 review): one per read,
/// since the two say different things (#1718 review). With one latch for
/// both, a `NetworkManager` that failed beside a networkd managing nothing
/// and then again after that networkd stopped was said once, as the first.
struct NmFailing {
    /// [`Fallback::ReadNm`], after networkd stopped.
    stopped: retry::FailureLatch,
    /// [`Fallback::ReadNmForIdle`], beside a networkd that manages nothing.
    idle: retry::FailureLatch,
}

impl NmFailing {
    const fn new() -> Self {
        Self {
            stopped: retry::FailureLatch::new(),
            idle: retry::FailureLatch::new(),
        }
    }

    /// The latch of the read `read` makes, or of the one that led to it:
    /// [`Fallback::ReadNmForIdle`] and [`Fallback::RecheckNetworkd`] are
    /// beside a networkd that runs; anything else is after it stopped.
    fn of(&mut self, read: Fallback) -> &mut retry::FailureLatch {
        if matches!(
            read,
            Fallback::ReadNmForIdle | Fallback::RecheckNetworkd { .. }
        ) {
            &mut self.idle
        } else {
            &mut self.stopped
        }
    }
}

/// What ended one step of [`fallback_reading`]: a sign off its
/// subscription, which [`Fallback::on_sign`] turns into the next step, the
/// step's own outcome, or a verdict from `listen`'s poll that networkd no
/// longer manages a link ([`wait_running`], #1726), which
/// [`Fallback::after_the_verdict`] does once the bus has said whether
/// `NetworkManager` has its name.
enum Moved {
    Sign(OwnerSign),
    To(Fallback),
    Verdict,
}

/// Say a read of `NetworkManager` by [`fallback_reading`] that failed with
/// `e`, which leaves the watch at `next`. A `NetworkManager` that is not
/// running is said by the step ([`say_fallback_step`]). One that is running
/// and failed to answer ([`Fallback::NmFailed`], or
/// [`Fallback::RecheckNetworkd`] beside a networkd that manages nothing) is
/// read again every [`NETWORKD_RECHECK`]: the first failure is a `warn!`,
/// the ones after it `debug!` until it answers (`info!`) or networkd is the
/// source again (#1713 review; until then every failure was a `debug!`, so a
/// `NetworkManager` that never answered was read every 10 s with nothing
/// said).
fn say_failed_read(e: &hytte_bus::BusError, next: Fallback, latches: &mut NmFailing) {
    if !matches!(
        next,
        Fallback::NmFailed { .. } | Fallback::RecheckNetworkd { .. }
    ) {
        tracing::debug!(error = %e, "networkd: NetworkManager is not running");
        return;
    }
    if !matches!(latches.of(next).record(false), retry::Report::Opened) {
        tracing::debug!(error = %e, "networkd: NetworkManager still failed to answer");
    } else if matches!(next, Fallback::NmFailed { .. }) {
        tracing::warn!(
            error = %e,
            every = ?NETWORKD_RECHECK,
            "networkd: systemd-networkd has stopped and NetworkManager is running but failed to \
             answer; keeping networkd's last links, marked as unanswered, and reading \
             NetworkManager again on a timer; this line does not repeat until it answers or \
             systemd-networkd is back"
        );
    } else {
        tracing::warn!(
            error = %e,
            every = ?NETWORKD_RECHECK,
            "networkd: systemd-networkd manages none of its links and NetworkManager is running \
             but failed to answer; keeping networkd's links and reading both again on a timer; \
             this line does not repeat until NetworkManager answers or networkd is the source \
             again"
        );
    }
}

/// Where [`fallback_reading`] stands: what it knows of networkd's name and of
/// `NetworkManager`, and so what it waits for next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fallback {
    /// Ask the bus whether networkd's name has an owner: on a timer while
    /// networkd runs on a bus without the watch's rule, and again after a
    /// question the bus did not answer ([`Fallback::Unsure`]). It asks at
    /// once, and takes no sign. (The watch starts with a read of networkd's
    /// links since the #1718 review, and a hole anywhere reads them since its
    /// re-review: a read answers whether networkd has an owner too.)
    Ask,
    /// The bus did not answer that: ask again after [`NETWORKD_RECHECK`], or
    /// on the next sign, or, while the watch's rule is not in, on `listen`'s
    /// verdict ([`sign_or_verdict`], #1739).
    Unsure,
    /// networkd has its name: wait for it to lose it, for `NetworkManager`
    /// to take its own, or for `listen`'s poll to find it managing no link
    /// (#1724, #1726, [`wait_running`]).
    Running,
    /// `NetworkManager` has taken its name while networkd has its own (or
    /// holds it, and `listen`'s poll found networkd managing no link,
    /// #1726): read networkd's links to see whether it manages one
    /// (#1688). `undecided` is how many undecided readings in a row came
    /// before this read, each followed by a timer that ran out
    /// ([`recheck_after`]).
    CheckNetworkd { undecided: u32 },
    /// That read was undecided or failed, or `NetworkManager` failed to
    /// answer the read after it: read networkd again at `until`, or on the
    /// next sign, with `undecided` its count.
    RecheckNetworkd {
        until: tokio::time::Instant,
        undecided: u32,
    },
    /// networkd runs and manages none of its links: read `NetworkManager`,
    /// which takes the list if it answers.
    ReadNmForIdle,
    /// networkd has no owner: wait for it to come back until `until`, the end
    /// of the grace period, and read `NetworkManager` then. While the
    /// watch's rule is not in, `listen`'s verdict is networkd back too
    /// ([`sign_or_verdict`], #1739).
    Stopped { until: tokio::time::Instant },
    /// networkd has stayed away for the grace period: read `NetworkManager`.
    ReadNm,
    /// `NetworkManager` is not running either: wait for one of the two to
    /// take its name, and, while the watch's rule is not in, ask the bus
    /// for both owners every [`NETWORKD_RECHECK`] and take `listen`'s
    /// verdict too, since neither owner change reaches the watch then (the
    /// #1738 review, LOW-1).
    NmAbsent,
    /// `NetworkManager` is running and failed to answer: read it again at
    /// `until`, or on the next sign, or, while the watch's rule is not in,
    /// on `listen`'s verdict ([`sign_or_verdict`], #1739).
    NmFailed { until: tokio::time::Instant },
}

impl Fallback {
    /// Whether `NetworkManager` losing its name is a sign to this step
    /// ([`next_sign`]): only to a check of networkd for it, which it ends
    /// (#1718 review, LOW-2). From #1724 to #1726 it was one to
    /// [`Self::Running`] too, to end the idle re-read's timer with it; the
    /// verdict that replaced the timer asks the bus about `NetworkManager`
    /// when it comes, so `Running` has nothing to end.
    fn takes_nm_loss(self) -> bool {
        matches!(
            self,
            Self::CheckNetworkd { .. } | Self::RecheckNetworkd { .. } | Self::ReadNmForIdle
        )
    }

    /// Whether the rule going is a sign to this step ([`next_sign`], #1710):
    /// only to the two whose wait counts on the rule, which then wait on
    /// their timers instead. [`Self::Running`] waits for networkd to lose its
    /// name, and [`Self::NmAbsent`] for either daemon to take its own (the
    /// #1738 review, LOW-1: until then a rule lost while the watch was there
    /// left it waiting for signs that could not come).
    fn takes_rule_out(self) -> bool {
        matches!(self, Self::Running | Self::NmAbsent)
    }

    /// Where the bus's answer to whether `NetworkManager`'s name has an
    /// owner, asked on a verdict that networkd no longer manages a link
    /// ([`Moved::Verdict`], #1726), leaves [`Self::Running`], or, on a bus
    /// without the watch's rule, [`Self::NmAbsent`], [`Self::Stopped`],
    /// [`Self::NmFailed`] or [`Self::Unsure`], where the verdict is a
    /// networkd back, or running, that no owner change announced (the #1738
    /// review, LOW-1; #1739): no owner leaves networkd the source, unread,
    /// since there is nothing to hand the list to; an owner checks networkd,
    /// as a `NetworkManager` that starts does. So does an answer the bus
    /// could not give: wrongly so, that costs a read of each, and the one of
    /// `NetworkManager` finds it not running; taken the other way, it would
    /// leave #1724 in place.
    fn after_the_verdict(answer: &Result<bool, hytte_bus::BusError>) -> Self {
        match answer {
            Ok(false) => {
                tracing::debug!(
                    "networkd: the poll found no managed link (or an undecided one) and NetworkManager \
                     has no bus name; keeping networkd as the link source"
                );
                Self::Running
            }
            Ok(true) => Self::CheckNetworkd { undecided: 0 },
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "networkd: could not ask whether NetworkManager has its bus name; reading \
                     systemd-networkd's links to see whether it still manages none"
                );
                Self::CheckNetworkd { undecided: 0 }
            }
        }
    }

    /// Where the bus's answer to "does networkd's name have an owner?" leaves
    /// the watch, asked at `now`: a networkd without one starts the grace
    /// period there.
    fn after_asking(
        answer: &Result<bool, hytte_bus::BusError>,
        now: tokio::time::Instant,
        grace: Duration,
    ) -> Self {
        match answer {
            Ok(true) => Self::Running,
            Ok(false) => Self::Stopped { until: now + grace },
            Err(_) => Self::Unsure,
        }
    }

    /// Where a read of networkd's links, made at `now` because
    /// `NetworkManager` took its name, leaves the watch, `undecided` being
    /// that read's count ([`Fallback::CheckNetworkd`], #1688). What the
    /// reading says is [`networkd_manages`]'s verdict, the test the probe and
    /// the takeover watch apply:
    ///
    /// - a link networkd manages keeps it the source: back to waiting;
    /// - none, and none undecided: read `NetworkManager`;
    /// - none, but a link undecided (`pending`, or its `Describe` failed):
    ///   read networkd again after [`recheck_after`]`(undecided)`, counting
    ///   one more. The source that has the list keeps it while a decided
    ///   reading may still come, since an undecided link may be one networkd
    ///   is about to configure;
    /// - still undecided after [`NETWORKD_RECHECK_FAST_TRIES`] re-reads in a
    ///   row (`undecided` at that count, 30 s on): read as none managed, so
    ///   read `NetworkManager` (#1718 review, LOW-2). udev answers for a
    ///   link in well under a second, so such a link stays undecided
    ///   ([`NETWORKD_RECHECK_FAST_TRIES`]): a systemd older than 249, with no
    ///   `Describe`, leaves every link so, as does a link stuck `pending`.
    ///   Until the review the check re-read such a networkd a minute apart
    ///   for the session, and `NetworkManager` never got the list, although
    ///   the start-up probe picks `NetworkManager` on that same host;
    /// - networkd not running: it has stopped, so the grace period starts
    ///   here, as for an answer that it has no owner;
    /// - a read that failed otherwise: again after the first interval, the
    ///   count unchanged, as the takeover watch reads a failed read again.
    ///
    /// Giving way on an undecided reading cannot flap. The takeover watch
    /// that runs once `NetworkManager` has the list takes it back only on a
    /// decided [`Manages::Yes`] ([`takes_over`]), and an undecided reading is
    /// not one: it reads such a networkd on its own back-off
    /// ([`recheck_after`]) and takes the list back once a link is managed,
    /// which is a networkd the probe would pick too.
    fn after_checking(
        reading: &Result<Vec<NetworkdLink>>,
        undecided: u32,
        now: tokio::time::Instant,
        grace: Duration,
    ) -> Self {
        match reading {
            Ok(links) => match networkd_manages(links) {
                Manages::Yes => Self::Running,
                Manages::No => Self::ReadNmForIdle,
                Manages::NotYet if undecided >= NETWORKD_RECHECK_FAST_TRIES => Self::ReadNmForIdle,
                Manages::NotYet => Self::RecheckNetworkd {
                    until: now + recheck_after(undecided),
                    undecided: undecided.saturating_add(1),
                },
            },
            Err(e) if networkd_not_running(e) => Self::Stopped { until: now + grace },
            Err(_) => Self::RecheckNetworkd {
                until: now + recheck_after(0),
                undecided,
            },
        }
    }

    /// Where a read of `NetworkManager` from this step that failed at `now`
    /// leaves the watch: the bus's no-owner answer is `NetworkManager` not
    /// running, since the read starts nothing; anything else is a
    /// `NetworkManager` that may answer the next read.
    ///
    /// From [`Fallback::ReadNmForIdle`] networkd is running, so a
    /// `NetworkManager` that is not running leaves it the source until
    /// `NetworkManager` next takes its name, and one that failed to answer is
    /// read again after [`NETWORKD_RECHECK`], networkd first, so the switch
    /// still follows a reading in which networkd manages nothing. That
    /// re-read of networkd counts as the last of its fast re-reads
    /// ([`NETWORKD_RECHECK_FAST_TRIES`]): networkd has been read as managing
    /// nothing already, so an undecided reading then reads `NetworkManager`
    /// at once. Until the #1718 re-review the count went back to 0, and a
    /// `NetworkManager` that failed beside an undecided networkd was read
    /// again only after three more undecided re-reads, 40 s on.
    fn after_failed_read(self, e: &hytte_bus::BusError, now: tokio::time::Instant) -> Self {
        match (self, e.is_no_owner()) {
            (Self::ReadNmForIdle, true) => Self::Running,
            (Self::ReadNmForIdle, false) => Self::RecheckNetworkd {
                until: now + NETWORKD_RECHECK,
                undecided: NETWORKD_RECHECK_FAST_TRIES,
            },
            (_, true) => Self::NmAbsent,
            (_, false) => Self::NmFailed {
                until: now + NETWORKD_RECHECK,
            },
        }
    }

    /// Where `sign`, taken off the subscription at `now`, leaves the watch.
    fn on_sign(self, sign: OwnerSign, now: tokio::time::Instant, grace: Duration) -> Self {
        match (self, sign) {
            // The rule going is no owner change: the step stays, and only
            // its wait changes, `Running`'s and `NmAbsent`'s to their timers
            // (#1710, the #1738 review).
            (state, OwnerSign::RuleOut) => state,
            // networkd losing its name while it runs, or while the watch
            // checks it beside a `NetworkManager` that started (#1688), is a
            // stop like any other.
            (
                Self::Running
                | Self::CheckNetworkd { .. }
                | Self::RecheckNetworkd { .. }
                | Self::ReadNmForIdle,
                OwnerSign::NetworkdLost,
            ) => Self::Stopped { until: now + grace },
            // `NetworkManager` has given its name up again while the watch
            // checks networkd for it: there is nothing to hand the list to,
            // so the check ends and networkd stays the source (#1718 review,
            // LOW-2). Until the review this was no sign at all, and an
            // undecided networkd went on being read for a `NetworkManager`
            // that was gone.
            (
                Self::CheckNetworkd { .. } | Self::RecheckNetworkd { .. } | Self::ReadNmForIdle,
                OwnerSign::NmLost,
            ) => Self::Running,
            // See whether networkd manages a link: read its links, which
            // answers whether it has an owner as well, as asking would.
            //
            // - `NetworkManager` has taken its name while networkd has its
            //   own, or while the watch is about to ask (#1688).
            // - During a check anything else may change what it finds
            //   (networkd or `NetworkManager` starting again, or an owner
            //   change lost in a hole), so it starts over at once, counting
            //   from 0; a hole needs no question of its own there, for the
            //   same reason.
            // - A hole, wherever the watch is: an owner change may have gone
            //   missing, networkd's or `NetworkManager`'s. The read answers
            //   whether networkd has an owner too, so it covers what asking
            //   would, and it reads a networkd that came back inside the
            //   hole, which is a networkd nobody has read (below). A networkd
            //   still away starts a new grace period from that read, since
            //   when it stopped is no longer known. While networkd runs, a
            //   `NetworkManager` that started inside the hole is read if
            //   networkd manages nothing (#1718 review, LOW-3). Until the
            //   re-review (LOW 1) a hole anywhere but `Running` only asked
            //   for networkd's owner, and a networkd back inside it went
            //   straight back to `Running`, unread: beside a
            //   `NetworkManager` that started in its restart gap, the list
            //   stayed on a networkd that manages nothing.
            // - networkd back after a stop, whether within the grace period
            //   or after it: a networkd nobody has read. One that manages a
            //   link is the source again, and `NetworkManager` is not read;
            //   one that manages none hands the list to a `NetworkManager`
            //   that answers. Until the #1718 review (LOW-1) this went
            //   straight back to `Running`, so a `NetworkManager` that
            //   started inside networkd's restart gap, or a networkd that
            //   restarted during a check, was forgotten, and the list stayed
            //   on a networkd that manages nothing.
            (
                Self::CheckNetworkd { .. } | Self::RecheckNetworkd { .. } | Self::ReadNmForIdle,
                _,
            )
            | (Self::Running | Self::Unsure, OwnerSign::NmOwned)
            | (_, OwnerSign::Hole)
            | (
                Self::Stopped { .. } | Self::ReadNm | Self::NmAbsent | Self::NmFailed { .. },
                OwnerSign::NetworkdOwned,
            ) => Self::CheckNetworkd { undecided: 0 },
            // The bus has not said whether networkd has an owner: ask again.
            // Only the timer of a watch without its rule asks (`Ask`), and
            // an owner change reaches such a watch only once the rule has
            // landed, which is a hole first.
            (Self::Ask | Self::Unsure, _) => Self::Ask,
            // networkd changing hands while it runs, with no loss seen.
            (_, OwnerSign::NetworkdOwned) => Self::Running,
            // `NetworkManager` has started since it was found not running,
            // or failed to answer: read it.
            (Self::NmAbsent | Self::NmFailed { .. }, OwnerSign::NmOwned) => Self::ReadNm,
            // Nothing that changes the step: `NetworkManager` starting while
            // networkd's grace period runs (it is read at the end of it) or
            // while it is being read (it is read again), networkd losing a
            // name it has lost already, and `NetworkManager` losing its own
            // anywhere but in a check (which [`next_sign`] passes over, so a
            // read of it in flight is not sent again).
            (state, OwnerSign::NetworkdLost | OwnerSign::NmOwned | OwnerSign::NmLost) => state,
        }
    }
}

/// Mark the poll's verdict seen on a step into [`Fallback::Stopped`] (#1740
/// review, LOW-1): that step was ended by a question or a read that has just
/// found networkd gone, so a verdict the poll sent before it says nothing
/// about it, and only one sent after it moves the step.
fn mark_verdict_seen_on_stop(
    verdict: &mut tokio::sync::watch::Receiver<Manages>,
    from: Fallback,
    to: Fallback,
) {
    if matches!(to, Fallback::Stopped { .. }) && !matches!(from, Fallback::Stopped { .. }) {
        verdict.mark_unchanged();
    }
}

/// Say networkd's return by the poll's verdict, with no sign, from a step
/// that waits for it without the rule (#1740 review, NIT-1), at `info!` as
/// the rule-in path says the same move. Whether it was one.
fn say_back_by_verdict(from: Fallback, to: Fallback, sign: Option<OwnerSign>) -> bool {
    let one = matches!(
        (from, to, sign),
        (
            Fallback::Stopped { .. } | Fallback::NmFailed { .. } | Fallback::NmAbsent,
            Fallback::Running,
            None
        )
    );
    if one {
        tracing::info!(
            "networkd: systemd-networkd answers again and NetworkManager is not running; \
             keeping systemd-networkd as the link source"
        );
    }
    one
}

/// Say one step of [`fallback_reading`] that is worth saying: from `from` to
/// `to`, moved by `sign` if a sign moved it, `starting` while neither a sign
/// nor a verdict has moved the watch yet ([`say_start_up_step`]), and
/// `verdict_check` while the check it is in was begun by a verdict (#1726).
fn say_fallback_step(
    from: Fallback,
    to: Fallback,
    sign: Option<OwnerSign>,
    grace: Duration,
    starting: bool,
    verdict_check: bool,
) {
    if starting && say_start_up_step(from, to) {
        return;
    }
    if say_back_by_verdict(from, to, sign) {
        return;
    }
    match (from, to, sign) {
        (
            Fallback::Running
            | Fallback::Ask
            | Fallback::CheckNetworkd { .. }
            | Fallback::RecheckNetworkd { .. }
            | Fallback::ReadNmForIdle,
            Fallback::Stopped { .. },
            _,
        ) => tracing::info!(
            ?grace,
            "networkd: systemd-networkd has no bus name; reading NetworkManager in place of it \
             unless it is back within the grace period"
        ),
        (
            Fallback::Running | Fallback::Unsure,
            Fallback::CheckNetworkd { .. },
            Some(OwnerSign::NmOwned),
        ) => {
            tracing::info!(
                "networkd: NetworkManager has started; reading systemd-networkd's links to see \
                 whether it manages one"
            );
        }
        (
            Fallback::Running
            | Fallback::Unsure
            | Fallback::Stopped { .. }
            | Fallback::ReadNm
            | Fallback::NmAbsent
            | Fallback::NmFailed { .. },
            Fallback::CheckNetworkd { .. },
            Some(OwnerSign::Hole),
        ) => {
            tracing::info!(
                "networkd: the watch may have missed an owner change; reading systemd-networkd's \
                 links to see whether it runs and manages one"
            );
        }
        (Fallback::Stopped { .. }, Fallback::CheckNetworkd { .. }, _) => tracing::info!(
            "networkd: systemd-networkd is back within the grace period; reading its links to see \
             whether it manages one"
        ),
        (
            Fallback::ReadNm | Fallback::NmAbsent | Fallback::NmFailed { .. },
            Fallback::CheckNetworkd { .. },
            _,
        ) => tracing::info!(
            "networkd: systemd-networkd is back; reading its links to see whether it manages one"
        ),
        (
            Fallback::CheckNetworkd { .. }
            | Fallback::RecheckNetworkd { .. }
            | Fallback::ReadNmForIdle,
            Fallback::Running,
            Some(OwnerSign::NmLost),
        ) => tracing::info!(
            "networkd: NetworkManager has given its bus name up again; keeping systemd-networkd \
             as the link source"
        ),
        (Fallback::CheckNetworkd { .. }, Fallback::Running, _) if verdict_check => {
            tracing::debug!(
                "networkd: systemd-networkd manages a link; keeping it as the link source"
            );
        }
        (Fallback::CheckNetworkd { .. }, Fallback::Running, _) => tracing::info!(
            "networkd: systemd-networkd manages a link; keeping it as the link source"
        ),
        (Fallback::CheckNetworkd { .. }, Fallback::ReadNmForIdle, _) => tracing::info!(
            "networkd: systemd-networkd manages none of its links (or has left one undecided \
             through every re-read); reading NetworkManager to take its place"
        ),
        (Fallback::CheckNetworkd { .. }, Fallback::RecheckNetworkd { until, undecided }, _) => {
            tracing::debug!(
                undecided,
                again_in = ?until.saturating_duration_since(tokio::time::Instant::now()),
                "networkd: systemd-networkd has not decided about a link yet, or did not answer; \
                 keeping it as the link source and reading it again"
            );
        }
        (Fallback::ReadNmForIdle, Fallback::Running, _) => tracing::info!(
            "networkd: NetworkManager is not running after all; keeping systemd-networkd as the \
             link source"
        ),
        (Fallback::ReadNm, Fallback::NmAbsent, _) => tracing::info!(
            "networkd: systemd-networkd has stopped and NetworkManager is not running; keeping \
             networkd's last links, marked as unanswered, until one of them starts"
        ),
        (from, to, sign) if from != to => {
            tracing::debug!(?from, ?to, ?sign, "networkd: stop watch");
        }
        _ => {}
    }
}

/// Say a step of the stop watch's start-up reads at `debug!`, if `from` to
/// `to` is one, and whether it was (#1718 re-review). The watch's first read
/// is judged as a check is, so on a healthy start-up it finds networkd
/// managing a link, or managing nothing beside no `NetworkManager`; said as
/// the check's steps, those were `info!` lines that sounded like a fallback
/// on every start-up. A networkd already gone, and a `NetworkManager` that
/// answers or fails to, are still said as they are anywhere else.
fn say_start_up_step(from: Fallback, to: Fallback) -> bool {
    match (from, to) {
        (Fallback::CheckNetworkd { .. }, Fallback::Running) => tracing::debug!(
            "networkd: at start-up, systemd-networkd manages a link; watching it as the link source"
        ),
        (Fallback::CheckNetworkd { .. }, Fallback::ReadNmForIdle) => tracing::debug!(
            "networkd: at start-up, systemd-networkd manages none of its links (or has left one \
             undecided through every re-read); reading NetworkManager in case it runs"
        ),
        (Fallback::ReadNmForIdle, Fallback::Running) => tracing::debug!(
            "networkd: at start-up, NetworkManager is not running; watching systemd-networkd as \
             the link source"
        ),
        _ => return false,
    }
    true
}

/// One sign [`fallback_reading`] or [`takeover_reading`] takes off its
/// `NameOwnerChanged` subscription ([`next_owner_sign`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OwnerSign {
    /// `org.freedesktop.network1` has a new owner.
    NetworkdOwned,
    /// `org.freedesktop.network1` lost its owner.
    NetworkdLost,
    /// `org.freedesktop.NetworkManager` has a new owner.
    NmOwned,
    /// `org.freedesktop.NetworkManager` lost its owner: what the takeover
    /// watch follows while `NetworkManager` has the list (#1718 review).
    NmLost,
    /// A marker (`Resubscribed`, `Lagged`): an owner change may have gone
    /// missing.
    Hole,
    /// Not an owner change: the bus has lost the watch's rule since it was
    /// in, and has not installed it again (#1710, [`OwnerRule::with_rule`]).
    /// It changes no step, and moves no state: it only makes a watch whose
    /// wait counted on the rule pick its wait without it
    /// ([`Fallback::takes_rule_out`]).
    RuleOut,
}

/// What one `NameOwnerChanged` body says to the two watches. `None` for any
/// other name and for a body that does not parse.
fn owner_sign(body: &zbus::Message) -> Option<OwnerSign> {
    let (name, _old, new) = body.body().deserialize::<(String, String, String)>().ok()?;
    if name == NETWORKD_NAME {
        Some(if new.is_empty() {
            OwnerSign::NetworkdLost
        } else {
            OwnerSign::NetworkdOwned
        })
    } else if name == crate::wifi_backend::NM_BUS_NAME {
        Some(if new.is_empty() {
            OwnerSign::NmLost
        } else {
            OwnerSign::NmOwned
        })
    } else {
        None
    }
}

/// Resolve on the next [`OwnerSign`]. A stream that ends never resolves, so
/// nothing spins on it.
async fn next_owner_sign<S>(items: &mut S) -> OwnerSign
where
    S: Stream<Item = SignalItem> + Unpin,
{
    while let Some(item) = items.next().await {
        match item {
            SignalItem::Event(evt) => {
                if let Some(sign) = owner_sign(&evt.body) {
                    return sign;
                }
            }
            SignalItem::Resubscribed | SignalItem::Lagged { .. } => return OwnerSign::Hole,
        }
    }
    std::future::pending().await
}

/// The stop watch's next sign for a step at `state`: [`next_owner_sign`],
/// or the owner rule landing late, which is a [`OwnerSign::Hole`]: an owner
/// change before it reached nobody ([`OwnerRule::with_rule`], #1713 review,
/// LOW-3).
///
/// The rule going ([`OwnerSign::RuleOut`], #1710) is a sign only to the
/// steps whose wait counts on the rule ([`Fallback::takes_rule_out`]),
/// which then wait on their timers instead. Every other step has a timer of
/// its own, or a read in flight that such a sign would drop and send again,
/// so there it is passed over.
///
/// `NetworkManager` losing its name is a sign only to a check of networkd
/// for it ([`Fallback::takes_nm_loss`]), which it ends (#1718 review,
/// LOW-2). Anywhere else it is passed over rather than handed on as a sign
/// that changes nothing, since such a sign would drop a read in flight and
/// send it again: a `NetworkManager` that leaves in the middle of being read
/// after networkd stopped fails that read as a whole, as before, and is not
/// read again for it. The unit test
/// `networkmanager_gone_while_it_is_read_after_a_stop_does_not_resend_the_read`
/// pins that; `n11` in `real_bus` sees it only when the loss lands while
/// the read is in flight, and `n12` cannot tell, since its resent read
/// ends with the same count as the retry it would replace (#1718
/// re-review).
async fn next_sign<H, S>(items: &mut S, rule: &OwnerRule<H>, state: Fallback) -> OwnerSign
where
    H: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
{
    loop {
        match rule.with_rule(next_owner_sign(items)).await {
            OwnerSign::NmLost if !state.takes_nm_loss() => {}
            OwnerSign::RuleOut if !state.takes_rule_out() => {}
            sign => return sign,
        }
    }
}

/// Ask the bus whether anyone owns networkd's name: the stop watch's
/// question on its timers while its rule is not in ([`fallback_reading`],
/// [`ask_whether_back`]), and after one the bus did not answer.
async fn networkd_has_owner() -> Result<bool, hytte_bus::BusError> {
    name_has_owner(NETWORKD_NAME).await
}

/// Ask the bus whether anyone owns `NetworkManager`'s name: the takeover
/// watch's question when it starts ([`takeover_reading`], #1718 re-review,
/// LOW 2), after a hole (#1725 review), every [`NETWORKD_RECHECK`] and
/// before every read while its rule is not in (#1724, #1710, the #1738
/// review), and before every read after a question the bus left unanswered
/// (#1710); and the stop watch's on each verdict from `listen`'s poll that
/// networkd no longer manages a link ([`Fallback::after_the_verdict`],
/// #1726), at each question on its timer without the rule beside such a
/// networkd (#1710), and on its timer without the rule while neither daemon
/// runs ([`ask_whether_back`], the #1738 review).
async fn networkmanager_has_owner() -> Result<bool, hytte_bus::BusError> {
    name_has_owner(crate::wifi_backend::NM_BUS_NAME).await
}

/// Ask the bus whether anyone owns `name`, under `call`'s own deadline. The
/// bus answers this itself, so unlike any call to the name it starts
/// nothing, and `no_auto_start` has nothing to apply to: the destination is
/// the bus, which is always there.
async fn name_has_owner(name: &str) -> Result<bool, hytte_bus::BusError> {
    call(BusKind::System, "org.freedesktop.DBus")
        .at_path("/org/freedesktop/DBus")
        .iface("org.freedesktop.DBus")
        .method("NameHasOwner")
        .args((name.to_owned(),))
        .send::<bool>()
        .await
}

/// Switch the link source to `NetworkManager` with the reading that decided
/// it, for the reason `handover` gives (#1688). The caller has already
/// dropped networkd's loop.
///
/// The source is retracted to [`LinkSource::Unknown`] first, then
/// `NetworkManager`'s list, its primary link and its label are written,
/// with nothing awaited in between. What that order guarantees is each
/// handle's own value, at every write: the label never names networkd once
/// the list is `NetworkManager`'s, nor `NetworkManager` while the list is
/// still networkd's. For a networkd that stopped the retraction is also
/// true: it has had no owner for the grace period, so its list is not
/// answered ([`listen`] has usually said so already). For one that runs and
/// manages nothing it is a withheld claim rather than a false one, for the
/// length of those writes.
///
/// It does not make the two handles one value. A reader that combines them
/// (`map_ref!` over [`links`] and [`link_source`]) is woken per handle and
/// can pair one handle's new value with the other's old one, so it can see a
/// mislabel for one poll: the #1718 review measured 38 in 100 000 switches.
/// No trollshell view tells the two sources apart today (the network panel's
/// `connection.rs` and the bar's `widgets/network.rs` read the source only
/// for whether anything answered), so nothing shows it; a view that names
/// the source would need the pair published as one value.
///
/// The writes go through `out` ([`LinkSink`]), so a test records their order
/// one write at a time (#1718 review, LOW-4).
fn fall_back(handover: Handover, links: Vec<Link>, out: &impl LinkSink) {
    match handover {
        Handover::Stopped => tracing::info!(
            links = links.len(),
            "networkd: systemd-networkd has stopped and NetworkManager answers; sourcing the link \
             list from NetworkManager until systemd-networkd manages a link again"
        ),
        Handover::ManagesNothing => tracing::info!(
            links = links.len(),
            "networkd: systemd-networkd manages none of its links and NetworkManager answers; \
             sourcing the link list from NetworkManager until systemd-networkd manages a link"
        ),
    }
    out.source(LinkSource::Unknown);
    crate::networkd_nm::publish_to(links, out);
}

/// Where a reading is published, one handle at a time: the service's three
/// handles ([`LinkHandles`]), or a test's recorder (#1718 review, LOW-4).
///
/// A switch's writes are synchronous, with nothing awaited between them, so
/// a recorder on another task sees the state between two of them only if it
/// happens to run in those microseconds: the order they land in cannot be
/// pinned from outside. [`fall_back`], [`publish_to`] and
/// [`crate::networkd_nm::publish_to`] write through this, so a test records
/// every state the order passes through.
pub(crate) trait LinkSink {
    /// The link list.
    fn links(&self, links: Vec<Link>);
    /// The primary link, picked from the list.
    fn primary(&self, primary: Option<Link>);
    /// The source the list came from.
    fn source(&self, source: LinkSource);
}

/// The service's three handles, as a [`LinkSink`].
pub(crate) struct LinkHandles<'a> {
    pub(crate) links: &'a Mutable<Vec<Link>>,
    pub(crate) primary: &'a Mutable<Option<Link>>,
    pub(crate) source: &'a Mutable<LinkSource>,
}

impl LinkSink for LinkHandles<'_> {
    fn links(&self, links: Vec<Link>) {
        self.links.set(links);
    }

    fn primary(&self, primary: Option<Link>) {
        self.primary.set(primary);
    }

    fn source(&self, source: LinkSource) {
        self.source.set_neq(source);
    }
}

/// networkd's own loop while it is the source: one read at once, then one
/// every 5 s, each published ([`refresh`]), with what each says networkd
/// manages sent to the stop watch on `verdict_out` when it changes (#1726).
/// It returns only if that first read fails, which [`listen_forever`]
/// retries.
///
/// The poll is the whole mechanism, because networkd announces no change it
/// could wait for instead. Until #1724 this also subscribed to a Manager
/// signal `StateChanged`, which networkd does not have: systemd 262.2
/// declares no D-Bus signal anywhere in networkd (`src/network/` has no
/// `SD_BUS_SIGNAL`, where `src/core` and `src/login` have theirs), so the
/// subscription never fired, and the poll was all `listen` ever ran on.
/// What networkd does emit is `PropertiesChanged`: on each link's own
/// object, for its state (one subscription per link, see
/// [`NETWORKD_IDLE_RECHECK`]), and on the Manager for the host's aggregate
/// `OperationalState`, `CarrierState`, `AddressState`, `IPv4AddressState`,
/// `IPv6AddressState` and `OnlineState` (`networkd-manager-bus.c:316-321`):
/// `manager_save` (`networkd-state-file.c:361`) folds them over every link
/// (`:378-424`) and emits the ones that changed (`:472-512`). The Manager's
/// would let a change in those reach the panel at once rather than within
/// 5 s, but it misses every change that leaves them as they were (an
/// address or route changing on one link of several, a link appearing while
/// another keeps the host routable), so the poll would stay all the same.
async fn listen(
    links_out: &Mutable<Vec<Link>>,
    primary_out: &Mutable<Option<Link>>,
    source_out: &Mutable<LinkSource>,
    verdict_out: &tokio::sync::watch::Sender<Manages>,
) -> Result<std::convert::Infallible> {
    // Initial poll.
    refresh(links_out, primary_out, source_out, verdict_out).await?;

    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Discard the immediate first tick (we already polled above).
    interval.tick().await;

    // networkd not running is said once, not every 5 s (#1652).
    let mut not_running = retry::FailureLatch::new();
    loop {
        interval.tick().await;
        let outcome = refresh(links_out, primary_out, source_out, verdict_out).await;
        log_refresh(&outcome, &mut not_running);
    }
}

/// Poll networkd once and publish the result, including whether networkd
/// answered at all ([`LinkSource`]), and send what the reading says
/// networkd manages ([`networkd_manages`]) to the stop watch on
/// `verdict_out` if that has changed ([`send_verdict`], #1726).
///
/// A failed read **retracts** the source to [`LinkSource::Unknown`] rather than
/// leaving the last reading looking authoritative: once nothing is answering, a
/// `None` primary is no longer evidence of being offline (#608). The link list
/// itself is left as it was — a stale reading is still a reading, and clearing it
/// would manufacture the "0 interface(s)" this change exists to stop. It sends
/// no verdict either: a read that failed says nothing about which links
/// networkd manages, and the stop watch follows networkd's name for a
/// networkd that stopped.
async fn refresh(
    links_out: &Mutable<Vec<Link>>,
    primary_out: &Mutable<Option<Link>>,
    source_out: &Mutable<LinkSource>,
    verdict_out: &tokio::sync::watch::Sender<Manages>,
) -> Result<()> {
    let links = match read_networkd_links().await {
        Ok(links) => links,
        Err(e) => {
            source_out.set_neq(LinkSource::Unknown);
            return Err(e);
        }
    };
    let manages = networkd_manages(&links);
    publish(links, links_out, primary_out, source_out);
    send_verdict(verdict_out, manages);
    Ok(())
}

/// Send `manages` to the stop watch on `verdict_out` if it differs from the
/// verdict last sent (#1726), so a networkd whose reading holds still wakes
/// nothing and every verdict the watch sees is a change
/// ([`stops_managing`]). A change between [`Manages::No`] and
/// [`Manages::NotYet`] is sent too, and moves the watch to a check again:
/// that is what hands the list over when a check has just kept networkd on
/// a managed link the poll then finds let go, and a second check costs one
/// question and one read, since the check makes every switching decision.
/// Nothing is awaited: [`refresh`] publishes and sends with nothing in
/// between.
fn send_verdict(verdict_out: &tokio::sync::watch::Sender<Manages>, manages: Manages) {
    verdict_out.send_if_modified(|last| {
        let changed = *last != manages;
        *last = manages;
        changed
    });
}

/// Publish one reading networkd answered: the links, the primary link picked
/// from them, and [`LinkSource::Networkd`], in that order and with nothing
/// awaited in between. [`refresh`] and the switch from another source
/// ([`take_over`], #1680) both publish through here. Every link networkd
/// lists is published, managed or not, as before #1688: an `unmanaged` link
/// is still a link of the host's, and networkd still reports its state and
/// addresses.
fn publish(
    links: Vec<NetworkdLink>,
    links_out: &Mutable<Vec<Link>>,
    primary_out: &Mutable<Option<Link>>,
    source_out: &Mutable<LinkSource>,
) {
    publish_to(
        links,
        &LinkHandles {
            links: links_out,
            primary: primary_out,
            source: source_out,
        },
    );
}

/// [`publish`], through a [`LinkSink`] (#1718 review, LOW-4).
fn publish_to(links: Vec<NetworkdLink>, out: &impl LinkSink) {
    let links: Vec<Link> = links.into_iter().map(|l| l.link).collect();
    let primary = links
        .iter()
        .max_by_key(|l| l.operational.priority())
        .filter(|l| l.operational.priority() > 0)
        .cloned();

    out.links(links);
    out.primary(primary);
    out.source(LinkSource::Networkd);
}

/// Read the link list from systemd-networkd's `ListLinks` + per-link
/// `Describe`.
///
/// Returns an error when the `org.freedesktop.network1` name is not on the bus
/// (e.g. networkd isn't running) — callers use that to fall back to the
/// `NetworkManager` source. There is no `/sys` fallback (rejected on #80/#91).
///
/// Every call is sent with `no_auto_start()` (#1652). The shell reads the
/// links on its own: the backend probe at start-up, the seed, the 5 s poll
/// and the two watches. networkd ships a D-Bus activation file
/// (`org.freedesktop.network1` → `dbus-org.freedesktop.network1.service`,
/// the unit alias `NixOS` installs when networkd is enabled), so a plain call
/// to the name with no owner started a networkd the user had stopped, and the
/// 5 s poll did so within 5 s. With the flag the bus answers
/// `NameHasNoOwner` ([`BusError::is_no_owner`](hytte_bus::BusError::is_no_owner)) instead: an error, as a networkd that
/// is not installed or not enabled always answered (`ServiceUnknown`, or the
/// failed activation's error), so the probe falls back to `NetworkManager`
/// on it the same way, and [`refresh`] keeps the links and retracts the
/// source.
///
/// That answer to a `Describe` or an `OperationalState` read is an error
/// for the whole read, not a link without addresses or state: networkd left
/// after answering `ListLinks`, and a list of every link address-less and in
/// state [`OperationalState::Unknown`] (what an unread state parses to) is
/// not what it had. So is the bus's `NoReply` to either call (#1680,
/// [`ends_the_read`]): networkd left while that call was in flight. Any
/// other error there is about that one link and costs only its addresses or
/// its state, as before.
///
/// Each link comes with its [`AdministrativeState`] and its [`NetworkFile`],
/// parsed from the same `Describe` JSON as its addresses (#1688): what
/// [`networkd_manages`] reads. A link whose `Describe` failed has
/// [`AdministrativeState::Unknown`], which is undecided, and
/// [`NetworkFile::Unnamed`].
async fn read_networkd_links() -> Result<Vec<NetworkdLink>> {
    // ListLinks returns array of (idx: i32, name: String, path: ObjectPath).
    let list: Vec<(i32, String, zbus::OwnedObjectPath)> = call(BusKind::System, NETWORKD_NAME)
        .at_path(MANAGER_PATH)
        .iface(MANAGER_IFACE)
        .method("ListLinks")
        .no_auto_start()
        .args(())
        .send()
        .await
        .context("ListLinks")?;

    let mut out = Vec::with_capacity(list.len());
    for (idx, name, path) in list {
        let path_str = path.as_str().to_string();

        let describe_json: String = match call(BusKind::System, NETWORKD_NAME)
            .at_path(path_str.clone())
            .iface(LINK_IFACE)
            .method("Describe")
            .no_auto_start()
            .args(())
            .send::<String>()
            .await
        {
            Ok(json) => json,
            Err(e) if ends_the_read(&e) => return Err(e).context("Describe"),
            Err(e) => {
                tracing::warn!(error = ?e, link = %name, "networkd Describe failed; treating link as address-less");
                String::new()
            }
        };

        // OperationalState is also in the Describe JSON, but older networkd
        // only exposes it as a property.  Read it directly so we always have it.
        let op_prop: String = match call(BusKind::System, NETWORKD_NAME)
            .at_path(path_str.clone())
            .iface("org.freedesktop.DBus.Properties")
            .method("Get")
            .no_auto_start()
            .args((LINK_IFACE, "OperationalState"))
            .send::<zbus::OwnedVariant>()
            .await
        {
            Ok(v) => String::try_from(v).unwrap_or_default(),
            Err(e) if ends_the_read(&e) => return Err(e).context("Get OperationalState"),
            Err(_) => String::new(),
        };

        // The `Describe` method returns a JSON blob; parse addresses & routes.
        // An empty one is what a failed `Describe` leaves (networkd answers
        // a JSON object), which has warned above already, so its parse
        // failure is only debug: a networkd whose `Describe` always fails
        // logs one warning per link per read, not two.
        let parsed = parse_describe(&describe_json)
            .inspect_err(|e| {
                if describe_json.is_empty() {
                    tracing::debug!(error = ?e, link = %name, "networkd Describe JSON parse failed; treating link as address-less");
                } else {
                    tracing::warn!(error = ?e, link = %name, "networkd Describe JSON parse failed; treating link as address-less");
                }
            })
            .unwrap_or_default();

        out.push(NetworkdLink {
            link: Link {
                idx,
                name,
                operational: OperationalState::parse(&op_prop),
                addresses: parsed.addresses,
                gateway_v4: parsed.gateway_v4,
                gateway_v6: parsed.gateway_v6,
                routes: parsed.routes,
            },
            administrative: parsed.administrative,
            network_file: parsed.network_file,
        });
    }
    Ok(out)
}

/// Does this answer to one link's call (`Describe`, the state read) end the
/// whole of [`read_networkd_links`], rather than cost that link its addresses
/// or its state? Only when it says nothing about the link:
///
/// - the bus's no-owner answer ([`BusError::is_no_owner`](hytte_bus::BusError::is_no_owner), #1652): networkd left after
///   answering `ListLinks`;
/// - `org.freedesktop.DBus.Error.NoReply` (#1680): the bus's answer to a
///   call whose recipient disconnected before replying ("Message recipient
///   disconnected from message bus without replying", measured on
///   `dbus-daemon` 1.16.4 against a networkd that exits mid-call). The
///   no-owner answer covers only the calls sent after networkd left; this is
///   the one that was in flight when it did. Read link by link, it published
///   that link in state [`OperationalState::Unknown`], labelled
///   [`LinkSource::Networkd`], until the next poll.
///
/// `NoReply` ends the read but is **not** networkd not running
/// ([`networkd_not_running`] stays the no-owner answer alone). Its name does
/// not say why the reply did not come: `dbus-daemon` answers it as well when
/// a reply timeout it is configured with (`reply_timeout`) runs out on a
/// networkd that is still there. So a refresh it ends is logged as the
/// failure it is ([`log_refresh`]), and the next poll's `ListLinks` says
/// whether networkd is gone. `hytte-bus`'s own deadline is
/// [`hytte_bus::BusError::Timeout`], which this does not match: a link whose
/// call ran out of time is still read as before.
///
/// `NetworkManager`'s reader follows the same rule for each device's reads
/// after `GetDevices` (`networkd_nm::read_nm_links`, #1713 review, LOW-1):
/// before it did, a `NetworkManager` that left mid-read was read as one with
/// no links, which the switch from a stopped networkd published as its
/// answer.
pub(crate) fn ends_the_read(e: &hytte_bus::BusError) -> bool {
    e.is_no_owner()
        || matches!(
            e,
            hytte_bus::BusError::Permanent { dbus_name: Some(name), .. }
                if name == "org.freedesktop.DBus.Error.NoReply"
        )
}

/// Did [`read_networkd_links`] fail because networkd is not running
/// ([`BusError::is_no_owner`](hytte_bus::BusError::is_no_owner), under whichever call's context)?
fn networkd_not_running(e: &anyhow::Error) -> bool {
    e.downcast_ref::<hytte_bus::BusError>()
        .is_some_and(hytte_bus::BusError::is_no_owner)
}

/// Say what one of [`listen`]'s refreshes is worth saying.
///
/// networkd not running ([`networkd_not_running`]) is said once at `info!`,
/// then at `debug!` for as long as it lasts, and its end once at `info!`
/// ([`retry::FailureLatch`]). Since #1652 the reads no longer start a
/// networkd that was stopped, so with one stopped every refresh fails that
/// way, and as a `warn!` each it was one line every 5 s. Any other failure is
/// a `warn!` each time, as before.
fn log_refresh(outcome: &Result<()>, not_running: &mut retry::FailureLatch) {
    match outcome {
        Ok(()) => {
            if matches!(not_running.record(true), retry::Report::Recovered) {
                tracing::info!("networkd answers again; the link list is live");
            }
        }
        Err(e) if networkd_not_running(e) => {
            if matches!(not_running.record(false), retry::Report::Opened) {
                tracing::info!(
                    error = ?e,
                    "networkd is not running (stopped?): keeping the last link list, marked as \
                     unanswered, and reading it every 5 s without starting networkd; this line \
                     does not repeat while networkd stays down"
                );
            } else {
                tracing::debug!(error = ?e, "networkd still not running");
            }
        }
        Err(e) => tracing::warn!(error = ?e, "networkd periodic refresh failed"),
    }
}

#[must_use]
pub fn service() -> NetworkdService {
    NetworkdService
}

pub fn links() -> impl Signal<Item = Vec<Link>> {
    registry::with(|r| {
        r.get::<NetworkdHandles>()
            .expect("networkd::service() not registered")
            .links
            .signal_cloned()
    })
}

pub fn primary() -> impl Signal<Item = Option<Link>> {
    registry::with(|r| {
        r.get::<NetworkdHandles>()
            .expect("networkd::service() not registered")
            .primary
            .signal_cloned()
    })
}

/// Cross-thread mirror of [`NetworkdHandles::primary`].
///
/// [`primary`] reads the thread-local registry, so only the GTK main thread can
/// call it; this bag is the `hytte_reactive::shared` route a sibling service's
/// tokio task takes instead — the same shape `upower`, `geoclue` and `places`
/// already publish. Inserted by [`NetworkdService::start`].
struct NetworkdShared {
    primary: Mutable<Option<Link>>,
}

/// A clone of the primary-link `Mutable`, for tokio tasks in sibling services
/// that cannot reach the main-thread-only registry. `None` until [`service`]
/// has started (or forever, in a shell that never registers it).
///
/// Its one consumer today is `geoclue`, which watches the `None` → `Some` edge
/// as "the link came back" and re-resolves the location there (#1170): a fix
/// that failed because the host was offline should not wait out the retry ramp
/// once it demonstrably is not.
pub(crate) fn shared_primary() -> Option<Mutable<Option<Link>>> {
    shared::get::<NetworkdShared>().map(|s| s.primary.clone())
}

/// Signal of whether any link manager is answering — see [`LinkSource`].
///
/// The companion to [`links`] and [`primary`]: those say *what* the link picture
/// is, this says whether anybody answered the question. Bind to it anywhere an
/// empty answer would otherwise be rendered as a negative fact (#608).
pub fn link_source() -> impl Signal<Item = LinkSource> {
    registry::with(|r| {
        r.get::<NetworkdHandles>()
            .expect("networkd::service() not registered")
            .source
            .signal()
    })
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct DescribeLink {
    addresses: Vec<DescribeAddress>,
    route_data: Vec<DescribeRoute>,
    /// `AdministrativeState` (#1688): empty when the key is missing. systemd
    /// 249 named the same `link_state_to_string` value `SetupState`
    /// (`src/network/networkd-json.c` at v249); v250 renamed it, so an
    /// Ubuntu 22.04 networkd would otherwise read as managing nothing.
    #[serde(alias = "SetupState")]
    administrative_state: String,
    /// `NetworkFile` and `NetworkFileDropins` (#1688): the `.network` file
    /// networkd applies to the link and its drop-ins, as paths. Missing for
    /// a link it applies none to. See [`NetworkFile`].
    network_file: String,
    network_file_dropins: Vec<String>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct DescribeAddress {
    family: i32,
    address: Vec<u8>,
    prefix_length: u8,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct DescribeRoute {
    family: i32,
    destination: Vec<u8>,
    destination_prefix_length: u8,
    gateway: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
pub(crate) struct ParsedDescribe {
    pub addresses: Vec<LinkAddress>,
    pub gateway_v4: Option<Ipv4Addr>,
    pub gateway_v6: Option<Ipv6Addr>,
    pub routes: Vec<RouteSummary>,
    pub administrative: AdministrativeState,
    pub network_file: NetworkFile,
}

pub(crate) fn parse_describe(json: &str) -> anyhow::Result<ParsedDescribe> {
    let raw: DescribeLink = serde_json::from_str(json).context("parse Describe JSON")?;
    let mut out = ParsedDescribe {
        administrative: AdministrativeState::parse(&raw.administrative_state),
        network_file: NetworkFile::classify(&raw.network_file, &raw.network_file_dropins),
        ..ParsedDescribe::default()
    };

    for a in raw.addresses {
        if let Some(addr) = bytes_to_ip(a.family, &a.address) {
            out.addresses.push(LinkAddress {
                addr,
                prefix_len: a.prefix_length,
            });
        }
    }

    for r in raw.route_data {
        let Some(dest) = bytes_to_ip(r.family, &r.destination) else {
            continue;
        };
        let gw = r.gateway.as_ref().and_then(|g| bytes_to_ip(r.family, g));
        let is_default = r.destination_prefix_length == 0
            && match dest {
                IpAddr::V4(v4) => v4.is_unspecified(),
                IpAddr::V6(v6) => v6.is_unspecified(),
            };
        if is_default {
            if let Some(IpAddr::V4(g4)) = gw {
                out.gateway_v4 = Some(g4);
            } else if let Some(IpAddr::V6(g6)) = gw {
                out.gateway_v6 = Some(g6);
            }
        }
        out.routes.push(RouteSummary {
            destination: dest,
            prefix_len: r.destination_prefix_length,
            gateway: gw,
            family: r.family,
        });
    }

    Ok(out)
}

fn bytes_to_ip(family: i32, bytes: &[u8]) -> Option<IpAddr> {
    match (family, bytes.len()) {
        (2, 4) => Some(IpAddr::V4(Ipv4Addr::new(
            bytes[0], bytes[1], bytes[2], bytes[3],
        ))),
        (10, 16) => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            Some(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- LinkSource (#608) ---

    #[test]
    fn only_a_daemon_that_answered_licenses_a_negative_claim() {
        // The whole point: `is_answering()` is the permission to render an empty
        // reading as a fact. Both non-answering states must withhold it.
        assert!(LinkSource::Networkd.is_answering());
        assert!(LinkSource::NetworkManager.is_answering());
        assert!(!LinkSource::Unknown.is_answering());
        assert!(
            !LinkSource::Unavailable.is_answering(),
            "knowing nothing manages the links says nothing about being online"
        );
    }

    #[test]
    fn a_service_that_has_read_nothing_claims_nothing() {
        // The default a freshly-started (or never-registered) service publishes.
        // If this were anything but `Unknown`, the panel would assert a state
        // before the probe had even run.
        assert_eq!(LinkSource::default(), LinkSource::Unknown);
        assert!(!LinkSource::default().is_answering());
        assert_eq!(NetworkdHandles::default().source.get(), LinkSource::Unknown);
    }

    #[test]
    fn only_the_no_backend_verdict_is_knowledge_on_its_own() {
        // `LinkBackend` is a plan, not an observation. Only "the bus answered and
        // neither daemon is there" can be published before a read lands.
        assert_eq!(
            LinkBackend::None.initial_source(),
            LinkSource::Unavailable,
            "a confirmed absence of managers is a positive finding"
        );
        assert_eq!(LinkBackend::Networkd.initial_source(), LinkSource::Unknown);
        assert_eq!(
            LinkBackend::NetworkManager.initial_source(),
            LinkSource::Unknown,
            "the NM verdict can come from an inconclusive probe (#607), so it \
             must not promote itself into a claim about the host"
        );
    }

    #[test]
    fn no_verdict_can_publish_a_named_source_before_a_read() {
        // Stated as an invariant over every variant, so a future backend added to
        // `LinkBackend` cannot quietly start claiming to answer at probe time.
        for backend in [
            LinkBackend::Networkd,
            LinkBackend::NetworkManager,
            LinkBackend::None,
        ] {
            assert!(
                !backend.initial_source().is_answering(),
                "{backend:?} claimed to be answering before reading anything"
            );
        }
    }

    // --- startup refresh retry (#621) ---
    //
    // Since #646 the retry *mechanism* — the doubling schedule, the attempt
    // budget, the give-up boundary — is tested once, in `crate::retry`, over the
    // shared type; so are the shipped constants' delay invariants (#665), over
    // *every* shipped policy rather than just this one. What is asserted here is
    // this seed's own claim: a failed refresh retries rather than ending the
    // task.

    /// A *bounded* policy with tiny delays, so the give-up path stays reachable
    /// and named. Deliberately not [`STARTUP_REFRESH_RETRY`] — these tests
    /// assert the decision; the shipped shape is asserted separately below.
    fn bounded() -> retry::Policy {
        retry::Policy {
            max_attempts: Some(3),
            initial: Duration::from_millis(10),
            max_backoff: Duration::from_millis(40),
        }
    }

    fn failed() -> Result<()> {
        Err(anyhow::anyhow!(
            "networkd went away between the probe and the seed"
        ))
    }

    #[test]
    fn a_refresh_that_landed_proceeds_immediately() {
        // A local binding rather than a helper fn: a function that always
        // returns `Ok` trips `clippy::unnecessary_wraps`, and the wrapper is the
        // whole point here — `step` decides on the `Result`, not on a bool.
        let landed: Result<()> = Ok(());
        assert_eq!(bounded().step(&landed, 1), retry::Step::Proceed);
        // Success ends the retrying whenever it arrives, not just first time.
        assert_eq!(bounded().step(&landed, 3), retry::Step::Proceed);
        assert_eq!(bounded().step(&landed, u32::MAX), retry::Step::Proceed);
    }

    #[test]
    fn a_failed_startup_refresh_retries_instead_of_ending_the_task() {
        // The regression: this used to `return`, latching `LinkSource::Unknown`
        // for the process lifetime. A failure must schedule another attempt.
        assert_eq!(
            bounded().step(&failed(), 1),
            retry::Step::Retry {
                after: Duration::from_millis(10)
            },
            "the first failed seed must retry, not go inert (#621)"
        );
        assert_eq!(
            bounded().step(&failed(), 2),
            retry::Step::Retry {
                after: Duration::from_millis(20)
            }
        );
    }

    /// The delays are deliberately **not** asserted here, and deliberately never
    /// against `STARTUP_REFRESH_RETRY.backoff(attempt)` — that is the expression
    /// `step` computes internally, so comparing against it pins only that `step`
    /// calls `backoff`, not that `backoff` produces a sane number. That
    /// tautology is what #665 filed: with it, `initial: Duration::ZERO` kept the
    /// whole suite green while turning the retry into a tight `error!` flood.
    /// `crate::retry`'s shipped-policy tests carry the real assertions, for this
    /// constant and `wifi::PROBE_RETRY` alike.
    #[test]
    fn the_shipped_policy_never_goes_inert() {
        // The decision on #621: unbounded. A bound would put the user back in
        // the reported state — panel stuck on "nothing has answered", restart
        // the only cure — whenever the bus takes longer than the bound.
        assert_eq!(
            STARTUP_REFRESH_RETRY.max_attempts, None,
            "the shipped startup-refresh policy must never give up; see \
             STARTUP_REFRESH_RETRY's docs and #621"
        );
        for attempt in [1_u32, 2, 8, 1_000, u32::MAX] {
            assert!(
                matches!(
                    STARTUP_REFRESH_RETRY.step(&failed(), attempt),
                    retry::Step::Retry { .. }
                ),
                "attempt {attempt}: a failed seed ended the task instead of retrying"
            );
        }
    }

    // --- parse_describe ---

    const SAMPLE_DESCRIBE: &str = r#"{
        "Index": 3,
        "Name": "wlp1s0",
        "AdministrativeState": "configured",
        "OperationalState": "routable",
        "Addresses": [
            {"Family": 2, "Address": [192, 168, 1, 42], "PrefixLength": 24}
        ],
        "RouteData": [
            {
                "Family": 2,
                "Destination": [0, 0, 0, 0],
                "DestinationPrefixLength": 0,
                "Gateway": [192, 168, 1, 1]
            },
            {
                "Family": 2,
                "Destination": [192, 168, 1, 0],
                "DestinationPrefixLength": 24
            }
        ]
    }"#;

    #[test]
    fn parses_describe_json_minimal() {
        let parsed = parse_describe(SAMPLE_DESCRIBE).expect("parse");
        assert_eq!(parsed.addresses.len(), 1);
        assert_eq!(
            parsed.addresses[0].addr,
            IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 42))
        );
        assert_eq!(parsed.addresses[0].prefix_len, 24);
        assert_eq!(
            parsed.gateway_v4,
            Some(std::net::Ipv4Addr::new(192, 168, 1, 1))
        );
        assert_eq!(parsed.gateway_v6, None);
        assert_eq!(parsed.routes.len(), 2);
        assert_eq!(parsed.administrative, AdministrativeState::Configured);
    }

    /// systemd 249 (Ubuntu 22.04) spells the key `SetupState`; the values are
    /// the same `link_state_to_string` names. It already writes `NetworkFile`
    /// for a link with a `.network` file, but no `NetworkFileDropins`
    /// (`link_build_json`, `networkd-json.c` at v249), so a configured link
    /// there is still networkd's own.
    ///
    /// **Falsification:** drop the `alias = "SetupState"` on
    /// `DescribeLink::administrative_state` and this reads `Unknown`.
    #[test]
    fn parses_systemd_249s_setup_state() {
        let json = r#"{
            "Index": 2,
            "Name": "enp0s1",
            "SetupState": "configured",
            "OperationalState": "routable",
            "NetworkFile": "/etc/systemd/network/40-enp0s1.network",
            "Addresses": []
        }"#;
        let parsed = parse_describe(json).expect("parse");
        assert_eq!(parsed.administrative, AdministrativeState::Configured);
        assert_eq!(parsed.network_file, NetworkFile::Other);
        assert_eq!(
            networkd_manages(&[NetworkdLink {
                link: link("enp0s1"),
                administrative: parsed.administrative,
                network_file: parsed.network_file,
            }]),
            Manages::Yes
        );
    }

    #[test]
    fn handles_unknown_fields() {
        let json = r#"{
            "Index": 1,
            "FutureField": "anything",
            "Addresses": [{"Family": 2, "Address": [10, 0, 0, 1], "PrefixLength": 8, "ExtraJunk": 99}]
        }"#;
        let parsed = parse_describe(json).expect("parse");
        assert_eq!(parsed.addresses.len(), 1);
        assert_eq!(
            parsed.administrative,
            AdministrativeState::Unknown,
            "a Describe with no AdministrativeState says nothing about it"
        );
    }

    // --- which links networkd manages (#1688) ---

    /// Every word systemd 262.2's `link_state_table` has
    /// (`src/network/networkd-link.c:3152-3160`), and what each says: four
    /// are networkd managing the link, `pending` and anything unread are
    /// undecided, and `unmanaged` and `linger` are neither.
    ///
    /// **Falsification:** count `unmanaged` as managed (or every state but
    /// `pending`, the issue's first wording) and its row fails; drop `failed`
    /// from `is_managed` and its row does; leave `Unknown` out of
    /// `is_undecided` (a settled "no", the rule until this row changed) and
    /// the two unread rows do.
    #[test]
    fn what_each_administrative_state_says() {
        for (word, managed, undecided) in [
            ("pending", false, true),
            ("initialized", true, false),
            ("configuring", true, false),
            ("configured", true, false),
            ("unmanaged", false, false),
            ("failed", true, false),
            ("linger", false, false),
            ("", false, true),
            ("routable", false, true),
        ] {
            let state = AdministrativeState::parse(word);
            assert_eq!(state.is_managed(), managed, "{word:?} ({state:?})");
            assert_eq!(state.is_undecided(), undecided, "{word:?} ({state:?})");
        }
        assert_eq!(
            AdministrativeState::parse("linger"),
            AdministrativeState::Linger
        );
        assert_eq!(
            AdministrativeState::parse("routable"),
            AdministrativeState::Unknown,
            "an operational state is not an administrative one"
        );
    }

    /// The one rule the probe and the switch share, over whole readings: one
    /// managed link anywhere in the list is enough, a list of `unmanaged`
    /// links (what a networkd with no `.network` files lists, `lo` first) is
    /// not, a link configured only by one of systemd's own files is not, a
    /// `failed` link with no `.network` file is not, and a `pending` or
    /// unread link with none managed waits for a later reading.
    ///
    /// **Falsification:** go back to "networkd lists a link" (`Yes` for any
    /// non-empty list) and the all-`unmanaged` row fails; ignore `pending`
    /// and the undecided row reads `No`; read an unread link as a settled
    /// "no" (the rule until #1688's follow-up) and the last row does; accept
    /// systemd's own files too (`!= NetworkFile::Unnamed` in
    /// `is_networkds_own`) and the container host reads `Yes`; count a
    /// managed link that names no file (`!= NetworkFile::Systemd`, the rule
    /// until the #1706 review) and the failed-before-any-file row reads
    /// `Yes`; drop `failed` from `is_managed` and the failed link with an
    /// operator's file reads `No`.
    #[test]
    fn networkd_manages_the_host_when_one_link_is_its_own() {
        assert_eq!(
            networkd_manages(&[unmanaged("lo"), unmanaged("enp0s1"), unmanaged("wlan0")]),
            Manages::No,
            "a networkd with no .network files manages nothing"
        );
        assert_eq!(networkd_manages(&[]), Manages::No);
        assert_eq!(
            networkd_manages(&[unmanaged("lo"), managed("eth0"), unmanaged("wlan0")]),
            Manages::Yes,
            "one link of its own is a networkd-managed host"
        );
        assert_eq!(
            networkd_manages(&[unmanaged("lo"), pending("eth0")]),
            Manages::NotYet
        );
        assert_eq!(
            networkd_manages(&[pending("lo"), managed("eth0")]),
            Manages::Yes,
            "a managed link settles it whatever else is pending"
        );
        assert_eq!(
            networkd_manages(&[
                unmanaged("lo"),
                unmanaged("enp0s1"),
                vendor_configured("ve-web")
            ]),
            Manages::No,
            "a NetworkManager box running a NixOS container: networkd configures only \
             the container's link, and only with systemd's own 80-container-ve.network"
        );
        assert_eq!(
            networkd_manages(&[vendor_configured("ve-web"), managed("eth0")]),
            Manages::Yes,
            "an operator's file beside systemd's settles it"
        );
        assert_eq!(
            networkd_manages(&[vendor_configured("ve-web"), pending("eth0")]),
            Manages::NotYet
        );
        assert_eq!(
            networkd_manages(&[
                unmanaged("lo"),
                listed("enp0s1", AdministrativeState::Failed, NetworkFile::Unnamed)
            ]),
            Manages::No,
            "a link networkd failed before it looked for a .network file is not one it manages"
        );
        assert_eq!(
            networkd_manages(&[
                unmanaged("lo"),
                listed("enp0s1", AdministrativeState::Failed, NetworkFile::Other)
            ]),
            Manages::Yes,
            "a link an operator's file matched and networkd failed to set up is"
        );
        assert_eq!(
            networkd_manages(&[unmanaged("lo"), unread("eth0")]),
            Manages::NotYet,
            "a link whose Describe failed is not a settled no"
        );
    }

    /// Which paths count as systemd's own `.network` files: the vendor
    /// directories, `/usr/lib` (and a split `/usr`'s `/lib`) and the systemd
    /// package's own directory in the nix store, files and drop-ins alike.
    /// Every directory an operator, a `NixOS` module or a generator writes
    /// stays someone else's, and so does any other store path.
    ///
    /// **Falsification:** match any `…/lib/systemd/network/` and the
    /// `/usr/local` and other-package rows fail; match on the file name
    /// (`80-container-*`) and the `/etc` and `/run` copies do; drop the store
    /// arm and the `NixOS` rows do; accept any store name that starts
    /// `systemd` and the look-alike rows do.
    #[test]
    fn which_paths_are_systemds_own() {
        for (path, own) in [
            (VENDOR_VE, true),
            ("/usr/lib/systemd/network/80-container-ve.network", true),
            ("/lib/systemd/network/80-container-ve.network", true),
            (
                "/usr/lib/systemd/network/80-container-ve.network.d/10-vendor.conf",
                true,
            ),
            (
                "/nix/store/0w7w0d22bs73hhdsxrz4lxgjay8x2dzg-systemd-minimal-262.2/lib/systemd/network/80-vm-vt.network",
                true,
            ),
            ("/etc/systemd/network/80-container-ve.network", false),
            (
                "/etc/systemd/network/80-container-ve.network.d/override.conf",
                false,
            ),
            ("/run/systemd/network/10-netplan-enp0s1.network", false),
            ("/usr/local/lib/systemd/network/50-wired.network", false),
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-unit-40-eth0.network/40-eth0.network",
                false,
            ),
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-my-units/lib/systemd/network/40-eth0.network",
                false,
            ),
            (
                "/nix/store/short-systemd-262.2/lib/systemd/network/x.network",
                false,
            ),
            // Store names that read like systemd's and are other packages'.
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-systemd-netcfg/lib/systemd/network/40-eth0.network",
                false,
            ),
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-systemd-wait-0.1.0/lib/systemd/network/40-eth0.network",
                false,
            ),
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-systemdunits/lib/systemd/network/40-eth0.network",
                false,
            ),
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-systemd-minimal-libs-262.2/lib/systemd/network/40-eth0.network",
                false,
            ),
            (
                "/nix/store/b5yhqk2c0mj9c4z0dp3ivzy5mxb1hv6k-systemd/lib/systemd/network/40-eth0.network",
                false,
            ),
            ("/usr/lib/systemd/network/", false),
            ("/usr/lib/systemd/network", false),
            ("/usr/lib/systemd/networkd.conf", false),
            ("", false),
        ] {
            assert_eq!(is_systemd_vendor_path(path), own, "{path:?}");
        }
    }

    /// What a `Describe`'s `NetworkFile` and `NetworkFileDropins` say,
    /// through the parse: no file is [`NetworkFile::Unnamed`], systemd's own
    /// file with no drop-in (or only its own) is [`NetworkFile::Systemd`], and
    /// one operator drop-in on it, or an operator's file, is
    /// [`NetworkFile::Other`].
    ///
    /// **Falsification:** classify on the file alone and the vendor file
    /// with an `/etc` drop-in reads `Systemd`; read the wrong keys (drop the
    /// field) and the store file reads `Unnamed`.
    #[test]
    fn whose_network_file_a_describe_names() {
        let describe = |file: Option<&str>, dropins: &[&str]| {
            let mut json = serde_json::json!({
                "Index": 4,
                "Name": "ve-web",
                "AdministrativeState": "configured",
                "OperationalState": "routable",
            });
            if let Some(file) = file {
                json["NetworkFile"] = file.into();
                json["NetworkFileDropins"] = dropins.into();
            }
            parse_describe(&json.to_string())
                .expect("parse")
                .network_file
        };
        assert_eq!(describe(None, &[]), NetworkFile::Unnamed);
        assert_eq!(describe(Some(VENDOR_VE), &[]), NetworkFile::Systemd);
        assert_eq!(
            describe(
                Some(VENDOR_VE),
                &["/usr/lib/systemd/network/80-container-ve.network.d/10-vendor.conf"]
            ),
            NetworkFile::Systemd
        );
        assert_eq!(
            describe(
                Some(VENDOR_VE),
                &["/etc/systemd/network/80-container-ve.network.d/override.conf"]
            ),
            NetworkFile::Other,
            "an operator's drop-in on systemd's file is the operator's configuration"
        );
        assert_eq!(
            describe(Some("/etc/systemd/network/40-eth0.network"), &[]),
            NetworkFile::Other
        );
        assert_eq!(
            parse_describe("").map(|p| p.network_file).ok(),
            None,
            "a failed Describe parses to nothing, which the read defaults"
        );
        assert_eq!(ParsedDescribe::default().network_file, NetworkFile::Unnamed);
        assert_eq!(
            ParsedDescribe::default().administrative,
            AdministrativeState::Unknown,
            "what a link whose Describe failed is read as"
        );
    }

    #[test]
    fn default_route_populates_gateway_v4() {
        let json = r#"{
            "RouteData": [
                {"Family": 2, "Destination": [10, 0, 0, 0], "DestinationPrefixLength": 8, "Gateway": [10, 0, 0, 1]},
                {"Family": 2, "Destination": [0, 0, 0, 0], "DestinationPrefixLength": 0, "Gateway": [192, 168, 0, 1]}
            ]
        }"#;
        let parsed = parse_describe(json).expect("parse");
        assert_eq!(
            parsed.gateway_v4,
            Some(std::net::Ipv4Addr::new(192, 168, 0, 1))
        );
    }

    // --- networkd not running (#1652) ---

    fn refused(name: &str) -> hytte_bus::BusError {
        hytte_bus::BusError::Permanent {
            reason: name.rsplit('.').next().unwrap_or(name).to_owned(),
            dbus_name: Some(name.to_owned()),
        }
    }

    /// The bus's no-owner answer is recognised through the context each of
    /// `read_networkd_links`' three calls wraps it in, and nothing else is
    /// read as networkd not running: not a networkd that answered with an
    /// error of its own, not the failed activation's error a plain call got,
    /// and not the right name in a `reason` alone.
    ///
    /// **Falsification:** match the name in the error's text instead
    /// (`e.to_string().contains("NameHasNoOwner")`, which shows only the
    /// context) and the wrapped answers are not recognised; let `is_no_owner`
    /// accept any `Permanent` and the other errors are.
    #[test]
    fn only_the_buses_no_owner_answer_reads_as_networkd_not_running() {
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
        ] {
            for call in ["ListLinks", "Describe", "Get OperationalState"] {
                let e = Err::<(), _>(refused(name)).context(call).unwrap_err();
                assert!(networkd_not_running(&e), "{call}: {name}");
            }
        }
        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.Spawn.ChildExited",
            "org.freedesktop.systemd1.NoSuchUnit",
            "org.freedesktop.DBus.Error.UnknownObject",
        ] {
            let e = Err::<(), _>(refused(name))
                .context("ListLinks")
                .unwrap_err();
            assert!(!networkd_not_running(&e), "{name}");
        }
        let in_reason_only = anyhow::Error::new(hytte_bus::BusError::Permanent {
            reason: "org.freedesktop.DBus.Error.NameHasNoOwner".to_owned(),
            dbus_name: None,
        });
        assert!(!networkd_not_running(&in_reason_only));
        assert!(!networkd_not_running(&anyhow::anyhow!("ListLinks")));
    }

    // --- the per-link calls that end the read (#1680) ---

    /// The bus's no-owner answer and its `NoReply` end the whole read; any
    /// other answer to a per-link call costs that link only, and so does
    /// `hytte-bus`'s own deadline. `NoReply` is not networkd not running:
    /// that stays the no-owner answer alone.
    ///
    /// **Falsification:** drop the `NoReply` arm of `ends_the_read` and its
    /// row fails; let `networkd_not_running` accept `NoReply` and the last
    /// assertion does.
    #[test]
    fn only_no_owner_and_no_reply_end_the_read() {
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NoReply",
        ] {
            assert!(ends_the_read(&refused(name)), "{name}");
        }
        for name in [
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.Timeout",
        ] {
            assert!(!ends_the_read(&refused(name)), "{name}");
        }
        assert!(!ends_the_read(&hytte_bus::BusError::Timeout {
            reason: "call timeout".to_owned(),
        }));
        let no_reply = Err::<(), _>(refused("org.freedesktop.DBus.Error.NoReply"))
            .context("Get OperationalState")
            .unwrap_err();
        assert!(
            !networkd_not_running(&no_reply),
            "NoReply must not read as networkd not running"
        );
    }

    // --- what a refresh logs (#1652, #1680 item 4) ---

    /// The refresh loop says networkd not running once, at `info!`, and its
    /// return once; every other failure is a `warn!` each time. The rule the
    /// #1679 review found nothing pinned: sending every failure down the
    /// not-running arm kept all 452 networkd, bluetooth and wifi tests green.
    ///
    /// **Falsification:** send every `Err` down the not-running arm of
    /// `log_refresh` and the real failures log no `warn!`; log the not-running
    /// arm at `warn!` and the refused rows do; drop the latch (log it every
    /// time at `info!`) and the `info!` count is wrong.
    #[test]
    fn a_real_refresh_failure_warns_and_networkd_not_running_does_not() {
        let failed = "networkd periodic refresh failed";
        let not_running = || {
            Err::<(), _>(refused("org.freedesktop.DBus.Error.NameHasNoOwner")).context("ListLinks")
        };
        let real = [
            Err::<(), _>(refused("org.freedesktop.DBus.Error.AccessDenied")).context("ListLinks"),
            Err::<(), _>(refused("org.freedesktop.DBus.Error.NoReply"))
                .context("Get OperationalState"),
            Err(anyhow::anyhow!("networkd answered something else")),
        ];
        let (captured, _guard) = hytte_config::test_support::capture();
        let mut latch = retry::FailureLatch::new();

        log_refresh(&not_running(), &mut latch);
        log_refresh(&not_running(), &mut latch);
        assert!(
            captured.warnings().is_empty(),
            "networkd not running warned: {:?}",
            captured.warnings()
        );
        for outcome in &real {
            log_refresh(outcome, &mut latch);
        }
        assert_eq!(
            captured.warnings(),
            vec![failed; real.len()],
            "every real failure warns, each time"
        );
        log_refresh(&Ok(()), &mut latch);

        let infos = captured.messages_at(tracing::Level::INFO);
        assert_eq!(
            infos.iter().filter(|m| m.contains("not running")).count(),
            1,
            "networkd not running is said once: {infos:?}"
        );
        assert_eq!(
            infos.iter().filter(|m| m.contains("answers again")).count(),
            1,
            "its end is said once: {infos:?}"
        );
    }

    // --- a networkd that starts after the shell (#1680) ---

    fn link(name: &str) -> Link {
        Link {
            name: name.to_owned(),
            operational: OperationalState::Routable,
            ..Link::default()
        }
    }

    /// systemd 262.2's own `80-container-ve.network`, where `NixOS` has it:
    /// the systemd package's `lib/systemd/network`.
    const VENDOR_VE: &str = "/nix/store/4hkhxjgvcdww7ahaiwnld5klv4m7f6py-systemd-262.2/lib/systemd/network/80-container-ve.network";

    /// A link networkd lists in `state`, with `file` its `.network` file.
    fn listed(name: &str, state: AdministrativeState, file: NetworkFile) -> NetworkdLink {
        NetworkdLink {
            link: link(name),
            administrative: state,
            network_file: file,
        }
    }

    /// A link networkd has configured with an operator's `.network` file.
    fn managed(name: &str) -> NetworkdLink {
        listed(name, AdministrativeState::Configured, NetworkFile::Other)
    }

    /// A link networkd has configured with one of systemd's own `.network`
    /// files: a container's `ve-*` link, by `80-container-ve.network`.
    fn vendor_configured(name: &str) -> NetworkdLink {
        listed(name, AdministrativeState::Configured, NetworkFile::Systemd)
    }

    /// A link networkd lists and leaves alone.
    fn unmanaged(name: &str) -> NetworkdLink {
        listed(name, AdministrativeState::Unmanaged, NetworkFile::Unnamed)
    }

    /// A link udev has not processed yet.
    fn pending(name: &str) -> NetworkdLink {
        listed(name, AdministrativeState::Pending, NetworkFile::Unnamed)
    }

    /// A link whose `Describe` failed.
    fn unread(name: &str) -> NetworkdLink {
        listed(name, AdministrativeState::Unknown, NetworkFile::Unnamed)
    }

    fn names(links: &[NetworkdLink]) -> Vec<String> {
        links.iter().map(|l| l.link.name.clone()).collect()
    }

    fn noc_item(name: &str, old: &str, new: &str) -> SignalItem {
        let body = zbus::Message::signal(
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
        )
        .build(&(name, old, new))
        .expect("build NameOwnerChanged");
        SignalItem::Event(hytte_bus::SignalEvent {
            body,
            sender: None,
            timestamp: std::time::SystemTime::now(),
        })
    }

    fn not_running() -> Result<Vec<NetworkdLink>> {
        Err::<Vec<NetworkdLink>, _>(refused("org.freedesktop.DBus.Error.NameHasNoOwner"))
            .context("ListLinks")
    }

    /// When a test subscription's match rule is installed (#1713 review,
    /// LOW-3), under paused time.
    #[derive(Clone, Copy, Debug)]
    enum RuleIn {
        /// At once: ready on the second poll.
        Now,
        /// This many seconds after the start.
        At(u64),
        /// Never: a bus that refuses it.
        Never,
        /// In and out as the script says, each entry the second it starts
        /// at and whether the rule is in from then on, and out before the
        /// first (#1710): `&[(0, true), (30, false)]` is a rule that is in at
        /// once and lost at 30 s on a reconnect whose rebuild the bus
        /// refuses for good.
        Script(&'static [(u64, bool)]),
    }

    impl RuleIn {
        /// Whether the rule is in at `now`, and when that next changes.
        fn at(
            self,
            started: tokio::time::Instant,
            now: tokio::time::Instant,
        ) -> (bool, Option<tokio::time::Instant>) {
            match self {
                Self::Now => (true, None),
                Self::At(secs) => {
                    let lands = started + Duration::from_secs(secs);
                    (now >= lands, (now < lands).then_some(lands))
                }
                Self::Never => (false, None),
                Self::Script(script) => {
                    let mut installed = false;
                    for &(secs, state) in script {
                        let at = started + Duration::from_secs(secs);
                        if at > now {
                            return (installed, Some(at));
                        }
                        installed = state;
                    }
                    (installed, None)
                }
            }
        }
    }

    /// How many times a [`Recording`] lets the wait for its rule to go
    /// resolve before it fails the test (#1710).
    ///
    /// The limit is what can see a busy loop at all. A watch that arms that
    /// wait while the rule is out has it resolve at once, on every pass, for
    /// the whole outage (`hytte-bus`'s "In a loop" rule). tokio's budget
    /// makes such a loop yield, but it wakes itself as it does, so the
    /// runtime is never idle and paused time never moves: no timeout in the
    /// test would end for an assertion to look at the record. A watch that
    /// waits on the rule as it should sees each loss once.
    const RULE_OUT_LIMIT: usize = 20;

    /// A subscription whose handshake is ready when its [`RuleIn`] says,
    /// counted from the instant given; with [`RuleIn::Now`] not until polled
    /// twice, so a wait that is created but not awaited to the end is
    /// caught. It logs into the same record as the reads: each time the wait
    /// for the rule resolves (`rule installed`, with the second unless
    /// [`RuleIn::Now`]), and each time the wait for it to go does (`rule out
    /// @<s>s`, #1710).
    struct Recording<'a>(
        &'a std::cell::RefCell<Vec<String>>,
        RuleIn,
        tokio::time::Instant,
    );

    impl Handshake for Recording<'_> {
        fn subscribed(&self) -> impl Future<Output = ()> {
            let Self(log, rule, started) = *self;
            async move {
                match rule {
                    RuleIn::Now => {
                        tokio::task::yield_now().await;
                        log.borrow_mut().push("rule installed".to_owned());
                    }
                    RuleIn::At(secs) => {
                        tokio::time::sleep_until(started + Duration::from_secs(secs)).await;
                        log.borrow_mut().push(format!("rule installed @{secs}s"));
                    }
                    RuleIn::Never => std::future::pending().await,
                    RuleIn::Script(_) => loop {
                        let now = tokio::time::Instant::now();
                        match rule.at(started, now) {
                            (true, _) => {
                                let secs = started.elapsed().as_secs();
                                log.borrow_mut().push(format!("rule installed @{secs}s"));
                                return;
                            }
                            (false, Some(change)) => tokio::time::sleep_until(change).await,
                            (false, None) => std::future::pending().await,
                        }
                    },
                }
            }
        }
    }

    impl RuleWatch for Recording<'_> {
        fn unsubscribed(&self) -> impl Future<Output = ()> {
            let Self(log, rule, started) = *self;
            async move {
                loop {
                    match rule.at(started, tokio::time::Instant::now()) {
                        (false, _) => break,
                        (true, Some(change)) => tokio::time::sleep_until(change).await,
                        (true, None) => std::future::pending().await,
                    }
                }
                let secs = started.elapsed().as_secs();
                let mut log = log.borrow_mut();
                log.push(format!("rule out @{secs}s"));
                let outs = log.iter().filter(|l| l.starts_with("rule out")).count();
                assert!(
                    outs <= RULE_OUT_LIMIT,
                    "the wait for the rule to go resolved {outs} times: a busy loop ({log:?})"
                );
            }
        }

        fn is_subscribed(&self) -> bool {
            let Self(_, rule, started) = *self;
            rule.at(started, tokio::time::Instant::now()).0
        }
    }

    /// Run [`takeover_reading`] from `from` over `items` and the scripted
    /// `reads`, recording the subscription, each item the watch takes off the
    /// stream (by the name it is about), each read, and each question whether
    /// `NetworkManager` has its name (`nm has owner`, answered `true`; #1718
    /// re-review; after a hole since the #1725 review, and at a read on a
    /// timer without the rule since #1724, or after an unanswered question
    /// since #1710). Returns the reading
    /// it took over with and the record, or `None` if it did not end within
    /// `budget` (paused time).
    async fn drive_takeover(
        from: LinkBackend,
        items: Vec<SignalItem>,
        reads: Vec<Result<Vec<NetworkdLink>>>,
        budget: Duration,
    ) -> (Option<Vec<String>>, Vec<String>) {
        drive_takeover_over(from, futures_util::stream::iter(items), reads, budget).await
    }

    /// [`drive_takeover`] over a stream of items rather than a list, so a
    /// test can time them (paused time); the stream is followed by nothing.
    async fn drive_takeover_over(
        from: LinkBackend,
        items: impl Stream<Item = SignalItem>,
        reads: Vec<Result<Vec<NetworkdLink>>>,
        budget: Duration,
    ) -> (Option<Vec<String>>, Vec<String>) {
        drive_takeover_ruled(RuleIn::Now, from, Vec::new(), items, reads, budget).await
    }

    /// [`drive_takeover_over`] on a bus that installs the watch's rule when
    /// `rule` says (#1713 review, LOW-3), and answers `nm`, in order, when
    /// asked whether `NetworkManager` has its name: `true` once those are
    /// out.
    async fn drive_takeover_ruled(
        rule: RuleIn,
        from: LinkBackend,
        nm: Vec<Result<bool, hytte_bus::BusError>>,
        items: impl Stream<Item = SignalItem>,
        reads: Vec<Result<Vec<NetworkdLink>>>,
        budget: Duration,
    ) -> (Option<Vec<String>>, Vec<String>) {
        let started = tokio::time::Instant::now();
        let log = std::cell::RefCell::new(Vec::new());
        let reads = std::cell::RefCell::new(std::collections::VecDeque::from(reads));
        let nm = std::cell::RefCell::new(std::collections::VecDeque::from(nm));
        let items = items
            .chain(futures_util::stream::pending())
            .inspect(|item| {
                log.borrow_mut().push(match item {
                    SignalItem::Event(evt) => {
                        let (name, _, new) = evt
                            .body
                            .body()
                            .deserialize::<(String, String, String)>()
                            .expect("a NameOwnerChanged body");
                        format!("{name} {}", if new.is_empty() { "lost" } else { "owned" })
                    }
                    SignalItem::Resubscribed | SignalItem::Lagged { .. } => "marker".to_owned(),
                });
            });
        let taken = tokio::time::timeout(
            budget,
            takeover_reading(
                from,
                || {
                    log.borrow_mut().push("subscribe".to_owned());
                    (Recording(&log, rule, started), Box::pin(items))
                },
                || {
                    log.borrow_mut().push("read".to_owned());
                    let reading = reads.borrow_mut().pop_front().expect("a scripted read");
                    async move { reading }
                },
                || {
                    let mut log = log.borrow_mut();
                    log.push("nm has owner".to_owned());
                    let asked = log.iter().filter(|l| *l == "nm has owner").count();
                    assert!(
                        asked <= QUESTION_LIMIT,
                        "asked about NetworkManager {asked} times: a busy loop ({log:?})"
                    );
                    let answer = nm.borrow_mut().pop_front().unwrap_or(Ok(true));
                    async move { answer }
                },
                recheck_after,
                NETWORKD_STOP_GRACE,
            ),
        )
        .await
        .ok()
        .map(|links| names(&links));
        (taken, log.into_inner())
    }

    /// How many times [`drive_takeover_ruled`] lets the watch ask whether
    /// `NetworkManager` has its name before it fails the test (the #1738
    /// review): a question on a timer whose deadline is not moved on is asked
    /// at once on every pass, and, as for [`RULE_OUT_LIMIT`], such a loop
    /// never lets paused time move. Ten minutes without the rule is 58.
    const QUESTION_LIMIT: usize = 100;

    /// The watch subscribes, waits for the bus to have the rule, and only
    /// then reads: a networkd already running by then is taken over at once,
    /// with nothing awaited from the stream (#1551's order).
    ///
    /// **Falsification:** read before `subscribe_then_snapshot` (the order
    /// #1551 fixed) and the record changes.
    #[tokio::test(start_paused = true)]
    async fn the_watch_reads_networkd_only_once_its_rule_is_in_place() {
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![Ok(vec![managed("eth0")])],
            NETWORKD_RECHECK,
        )
        .await;
        assert_eq!(taken, Some(vec!["eth0".to_owned()]));
        assert_eq!(log, ["subscribe", "rule installed", "read"]);
    }

    /// On a bus that never installs the watch's rule, networkd is read at
    /// the deadline ([`NETWORKD_RECHECK`]) without it, and a networkd
    /// running by then is taken over (#1713 review, LOW-3).
    ///
    /// **Falsification:** wait for the rule with no deadline and networkd
    /// is never read.
    #[tokio::test(start_paused = true)]
    async fn a_takeover_watch_whose_rule_never_lands_reads_at_the_deadline() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_ruled(
            RuleIn::Never,
            LinkBackend::NetworkManager,
            vec![Ok(true)],
            futures_util::stream::empty(),
            vec![Ok(vec![managed("eth0")])],
            NETWORKD_RECHECK * 3,
        )
        .await;
        assert_eq!(taken, Some(vec!["eth0".to_owned()]), "{log:?}");
        assert_eq!(started.elapsed(), NETWORKD_RECHECK);
        assert_eq!(log, ["subscribe", "read"]);
    }

    /// A rule that lands after the deadline reads networkd again: a
    /// networkd that started before the rule announced itself to nobody
    /// (#1713 review, LOW-3). It asks whether `NetworkManager` still has its
    /// name first, since a loss of that name before the rule reached nobody
    /// either (#1725 review, LOW 3). The rule lands at 15 s, before the
    /// watch's first read without it (20 s, #1710), so the landing is what
    /// reads.
    ///
    /// **Falsification:** ignore the rule landing and the second read comes
    /// only at 20 s, the timer's; treat it as networkd changing hands
    /// (`Woken::Sign`) and the second question is not asked.
    #[tokio::test(start_paused = true)]
    async fn a_takeover_watchs_rule_that_lands_late_reads_networkd_again() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_ruled(
            RuleIn::At(15),
            LinkBackend::NetworkManager,
            vec![Ok(true)],
            futures_util::stream::empty(),
            vec![not_running(), Ok(vec![managed("eth0")])],
            NETWORKD_RECHECK * 6,
        )
        .await;
        assert_eq!(taken, Some(vec!["eth0".to_owned()]), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(15));
        assert_eq!(
            log,
            [
                "subscribe",
                "read",
                "nm has owner",
                "rule installed @15s",
                "nm has owner",
                "read"
            ]
        );
    }

    /// While the takeover watch's rule is not in, it reads networkd every
    /// [`NETWORKD_RECHECK`], whatever the last reading was, since no owner
    /// change reaches it (#1710; the design's Q2, answer A). Until #1710 a
    /// networkd that was not running, on a bus that refused the rule, was
    /// never read again: the watch waited for an owner change that could
    /// not come. The two cases are the rule never landing (the first read at
    /// its deadline, 10 s) and the rule lost at 30 s on a reconnect whose
    /// rebuild the bus refuses; networkd starts at 45 s either way.
    ///
    /// **Falsification:** drop the 10 s timer while the rule is out and
    /// neither case ends; read the rule as in once it has landed (the
    /// latched flag before #1710) and the second does not.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_the_takeover_watch_reads_networkd_every_ten_seconds() {
        for (case, rule, not_running_reads, log_want) in [
            (
                // Read at 10, 20, 30 and 40 s, finding it not running.
                "the rule never lands",
                RuleIn::Never,
                4,
                vec!["subscribe", "read", "read", "read", "read", "read"],
            ),
            (
                // Read at 0 and 40 s, finding it not running.
                "the rule is lost at 30 s",
                RuleIn::Script(&[(0, true), (30, false)]),
                2,
                vec![
                    "subscribe",
                    "rule installed @0s",
                    "read",
                    "rule out @30s",
                    "read",
                    "read",
                ],
            ),
        ] {
            let started = tokio::time::Instant::now();
            let mut reads: Vec<_> = (0..not_running_reads).map(|_| not_running()).collect();
            reads.push(Ok(vec![managed("eth0")]));
            let (taken, log) = drive_takeover_ruled(
                rule,
                LinkBackend::None,
                Vec::new(),
                futures_util::stream::empty(),
                reads,
                NETWORKD_IDLE_RECHECK * 10,
            )
            .await;
            assert_eq!(taken, Some(vec!["eth0".to_owned()]), "{case}: {log:?}");
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(50),
                "{case}: {log:?}"
            );
            assert_eq!(log, log_want, "{case}");
        }
    }

    /// networkd is read again when its name gains an owner, and on nothing
    /// else on the stream: not another name changing hands, not
    /// `NetworkManager` taking its name, and not networkd losing its owner.
    ///
    /// **Falsification:** read on any event (the wait in `takeover_reading`
    /// breaking on every sign) and the second read moves up the record, to
    /// right after the unrelated name.
    #[tokio::test(start_paused = true)]
    async fn networkd_is_read_again_when_it_gains_an_owner() {
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            vec![
                noc_item("org.bluez", "", ":1.3"),
                noc_item(NM_NAME, "", ":1.20"),
                noc_item(NETWORKD_NAME, ":1.4", ""),
                noc_item(NETWORKD_NAME, "", ":1.9"),
            ],
            vec![not_running(), Ok(vec![managed("eth0"), managed("wlan0")])],
            NETWORKD_RECHECK * 3,
        )
        .await;
        assert_eq!(taken, Some(vec!["eth0".to_owned(), "wlan0".to_owned()]));
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "org.bluez owned",
                "org.freedesktop.NetworkManager owned",
                "org.freedesktop.network1 lost",
                "org.freedesktop.network1 owned",
                "read",
            ]
        );
    }

    /// A marker is read as an owner change that may have gone missing: the
    /// watch reads again.
    ///
    /// **Falsification:** read `OwnerSign::Hole` as nothing in
    /// `takeover_reading`'s wait and the watch does not end.
    #[tokio::test(start_paused = true)]
    async fn a_marker_reads_networkd_again() {
        for marker in [SignalItem::Resubscribed, SignalItem::Lagged { skipped: 3 }] {
            let (taken, log) = drive_takeover(
                LinkBackend::None,
                vec![marker],
                vec![not_running(), Ok(vec![managed("eth0")])],
                NETWORKD_RECHECK * 3,
            )
            .await;
            assert_eq!(taken, Some(vec!["eth0".to_owned()]));
            assert_eq!(
                log,
                ["subscribe", "rule installed", "read", "marker", "read"]
            );
        }
    }

    /// From `NetworkManager`, a networkd that lists only links it leaves
    /// alone (what a networkd with no `.network` files lists, #1688) is not
    /// taken over, and the watch goes on to the next owner, with no fast
    /// timer: that answer is settled. It is read again only a minute later
    /// ([`NETWORKD_IDLE_RECHECK`], #1722), since it may start managing a link
    /// without changing hands. A networkd that manages one of its links is
    /// taken over. From no source at all, any answer is.
    ///
    /// **Falsification:** take over from `NetworkManager` on any answer (or
    /// on any listed link, the rule until #1688) and the first case ends on
    /// the unmanaged reading; time the idle reading with the fast re-check
    /// and the second ends at 10 s; drop its timer (the watch before #1722)
    /// and the second does not end; require a managed link from `None` and
    /// the last case does not end.
    #[tokio::test(start_paused = true)]
    async fn only_a_networkd_that_manages_a_link_replaces_networkmanager() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            vec![noc_item(NETWORKD_NAME, "", ":1.9")],
            vec![
                Ok(vec![
                    unmanaged("lo"),
                    unmanaged("enp0s1"),
                    unmanaged("wlan0"),
                ]),
                Ok(vec![unmanaged("lo"), managed("eth0")]),
            ],
            NETWORKD_RECHECK * 3,
        )
        .await;
        assert_eq!(taken, Some(vec!["lo".to_owned(), "eth0".to_owned()]));
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "org.freedesktop.network1 owned",
                "read"
            ]
        );
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "an unmanaged reading was read again on a timer"
        );

        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![Ok(vec![unmanaged("lo")]), Ok(vec![managed("eth0")])],
            NETWORKD_RECHECK * 10,
        )
        .await;
        assert_eq!(
            taken,
            Some(vec!["eth0".to_owned()]),
            "an unmanaged networkd is read again a minute later (#1722)"
        );
        // With the rule in, the re-read asks nothing first (#1725 review,
        // LOW 3).
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "read"
            ]
        );
        assert_eq!(started.elapsed(), NETWORKD_IDLE_RECHECK);

        let (taken, _) = drive_takeover(
            LinkBackend::None,
            Vec::new(),
            vec![Ok(vec![unmanaged("lo")])],
            NETWORKD_RECHECK,
        )
        .await;
        assert_eq!(
            taken,
            Some(vec!["lo".to_owned()]),
            "from no source, any answer"
        );
    }

    /// A reading with a link networkd has not decided about (`pending`), or
    /// one whose `Describe` failed, and none it manages is read again after
    /// the re-check interval, with no owner change to wake it: networkd has
    /// just started and is still waiting on udev, or failed to describe the
    /// link this time. The reading after that settles it (#1688).
    ///
    /// **Falsification:** read `NotYet` as settled (no timer) and the watch
    /// does not end; count `pending` as managed and it ends on the first
    /// read; read an unread link as a settled "no" and the second case does
    /// not end.
    #[tokio::test(start_paused = true)]
    async fn an_undecided_networkd_is_read_again_on_a_timer() {
        for undecided in [pending("eth0"), unread("eth0")] {
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover(
                LinkBackend::NetworkManager,
                Vec::new(),
                vec![
                    Ok(vec![unmanaged("lo"), undecided.clone()]),
                    Ok(vec![unmanaged("lo"), managed("eth0")]),
                ],
                NETWORKD_RECHECK * 3,
            )
            .await;
            let state = undecided.administrative;
            assert_eq!(
                taken,
                Some(vec!["lo".to_owned(), "eth0".to_owned()]),
                "{state:?}"
            );
            assert_eq!(
                log,
                [
                    "subscribe",
                    "rule installed",
                    "read",
                    "nm has owner",
                    "read"
                ],
                "{state:?}"
            );
            assert_eq!(started.elapsed(), NETWORKD_RECHECK, "{state:?}");
        }
    }

    /// A networkd that stays undecided is read [`NETWORKD_RECHECK`] apart
    /// for [`NETWORKD_RECHECK_FAST_TRIES`] re-reads and
    /// [`NETWORKD_RECHECK_SLOW`] apart after that, rather than every 10 s for
    /// the session (#1688).
    ///
    /// **Falsification:** make `recheck_after` always answer
    /// `NETWORKD_RECHECK` and the watch ends 90 s early; never reset it
    /// (count from the first re-read of the session) and nothing here
    /// changes, which is the next test's job.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_that_stays_undecided_is_read_less_often() {
        let undecided = || Ok(vec![unmanaged("lo"), pending("eth0")]);
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![
                undecided(),
                undecided(),
                undecided(),
                undecided(),
                undecided(),
                Ok(vec![unmanaged("lo"), managed("eth0")]),
            ],
            NETWORKD_RECHECK_SLOW * 10,
        )
        .await;
        assert_eq!(taken, Some(vec!["lo".to_owned(), "eth0".to_owned()]));
        assert_eq!(log.iter().filter(|l| *l == "read").count(), 6);
        assert_eq!(
            started.elapsed(),
            NETWORKD_RECHECK * NETWORKD_RECHECK_FAST_TRIES + NETWORKD_RECHECK_SLOW * 2,
            "three re-reads 10 s apart, then two a minute apart"
        );
        assert_eq!(
            [0, 1, 2, 3, 4, u32::MAX].map(recheck_after),
            [
                NETWORKD_RECHECK,
                NETWORKD_RECHECK,
                NETWORKD_RECHECK,
                NETWORKD_RECHECK_SLOW,
                NETWORKD_RECHECK_SLOW,
                NETWORKD_RECHECK_SLOW,
            ]
        );
    }

    /// A sign from the bus starts the re-reads at [`NETWORKD_RECHECK`]
    /// again: networkd that has gained an owner while the watch was reading
    /// it a minute apart is a networkd that has just started, whose links
    /// may settle in seconds (#1688).
    ///
    /// Four undecided readings (10 s apart, then a minute's wait), with
    /// networkd changing hands 45 s in: the read it wakes is undecided too,
    /// and the next is 10 s after it, at 55 s, not a minute after it.
    ///
    /// **Falsification:** keep counting across a wake (`undecided` not set
    /// back to 0 when `woken`) and the last read lands at 105 s; drop the
    /// back-off altogether and the fifth read lands at 40 s, so the watch ends on the
    /// owner change at 45 s.
    #[tokio::test(start_paused = true)]
    async fn an_owner_change_starts_the_re_reads_fast_again() {
        let undecided = || Ok(vec![unmanaged("lo"), pending("eth0")]);
        let items = futures_util::stream::iter([(
            Duration::from_secs(45),
            noc_item(NETWORKD_NAME, "", ":1.9"),
        )])
        .then(|(after, item)| async move {
            tokio::time::sleep(after).await;
            item
        });
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            items,
            vec![
                undecided(),
                undecided(),
                undecided(),
                undecided(),
                undecided(),
                Ok(vec![unmanaged("lo"), managed("eth0")]),
            ],
            NETWORKD_RECHECK_SLOW * 10,
        )
        .await;
        assert_eq!(taken, Some(vec!["lo".to_owned(), "eth0".to_owned()]));
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "read",
                "read",
                "read",
                "org.freedesktop.network1 owned",
                "read",
                "read",
            ]
        );
        assert_eq!(started.elapsed(), Duration::from_secs(55));
    }

    /// A reading that waits for the bus rather than a timer ends the count
    /// of undecided readings, so the next undecided reading is read again
    /// [`NETWORKD_RECHECK`] later, not [`NETWORKD_RECHECK_SLOW`] (#1688, the
    /// #1706 review's R3 and LOW-2): networkd that stops, or answers that it
    /// manages nothing, and is then seen again is a networkd whose links may
    /// be about to settle.
    ///
    /// Four undecided readings take the count to four (the fourth waits a
    /// minute, to 90 s). The fifth read, at 90 s, finds networkd not running,
    /// which waits for the bus, or answering with every link `unmanaged`,
    /// which waits for the bus or the idle re-read a minute on, at 150 s
    /// (#1722). networkd gains an owner at 120 s, before either, the read it
    /// wakes is undecided, and the managed reading after it is at 130 s.
    ///
    /// **Falsification:** the wake at 120 s is a `Sign`, which resets the
    /// count by itself, whichever reading waited for it, so removing a single
    /// alternative from the reset arm changes nothing here. Keep the count
    /// across every `Sign` wake (a `(_, Woken::Sign) => undecided` arm ahead
    /// of the reset) and the undecided reading at 120 s waits a minute, so
    /// both cases end at 180 s. What an idle reading woken by its own timer
    /// does to the count is pinned by
    /// `an_idle_reading_woken_by_its_own_timer_ends_the_undecided_count`.
    #[tokio::test(start_paused = true)]
    async fn a_reading_that_waits_for_the_bus_ends_the_undecided_count() {
        let undecided = || Ok(vec![unmanaged("lo"), pending("eth0")]);
        let settled = || Ok(vec![unmanaged("lo"), managed("eth0")]);
        for (case, waits_for_the_bus) in [
            ("networkd not running", not_running()),
            (
                "networkd managing nothing",
                Ok(vec![unmanaged("lo"), unmanaged("eth0")]),
            ),
        ] {
            let items = futures_util::stream::iter([(
                Duration::from_secs(120),
                noc_item(NETWORKD_NAME, "", ":1.9"),
            )])
            .then(|(after, item)| async move {
                tokio::time::sleep(after).await;
                item
            });
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover_over(
                LinkBackend::NetworkManager,
                items,
                vec![
                    undecided(),
                    undecided(),
                    undecided(),
                    undecided(),
                    waits_for_the_bus,
                    undecided(),
                    settled(),
                ],
                NETWORKD_RECHECK_SLOW * 10,
            )
            .await;
            assert_eq!(
                taken,
                Some(vec!["lo".to_owned(), "eth0".to_owned()]),
                "{case}"
            );
            assert_eq!(
                log,
                [
                    "subscribe",
                    "rule installed",
                    "read",
                    "nm has owner",
                    "read",
                    "read",
                    "read",
                    "read",
                    "org.freedesktop.network1 owned",
                    "read",
                    "read",
                ],
                "{case}"
            );
            assert_eq!(started.elapsed(), Duration::from_secs(130), "{case}");
        }
    }

    /// An idle reading that its own minute's timer wakes ends the count of
    /// undecided readings too (#1722): the next undecided reading is read
    /// [`NETWORKD_RECHECK`] later, not [`NETWORKD_RECHECK_SLOW`]. This is the
    /// only wake whose reset nothing else covers (a `Sign` or `NmGone` wake
    /// resets anyway).
    ///
    /// networkd is undecided at 0, 10, 20 and 30 s (the count is three, so
    /// the next wait is slow), idle at 90 s, undecided at 150 s (the idle
    /// timer), and managing at 160 s: the list is taken at 160 s.
    ///
    /// **Falsification:** make `(NextRead::Idle, Woken::Timer)` keep the
    /// count (`=> undecided`) and the read after 150 s waits a minute, so the
    /// list is taken at 210 s.
    #[tokio::test(start_paused = true)]
    async fn an_idle_reading_woken_by_its_own_timer_ends_the_undecided_count() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![
                Ok(undecided()),
                Ok(undecided()),
                Ok(undecided()),
                Ok(undecided()),
                Ok(idle()),
                Ok(undecided()),
                Ok(managing()),
            ],
            NETWORKD_IDLE_RECHECK * 10,
        )
        .await;
        assert_eq!(taken, Some(names(&managing())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(160), "{log:?}");
    }

    /// A read that fails for a reason other than networkd not running is
    /// read again after the re-check interval, with no owner change to wake
    /// it: networkd may be there. One that finds networkd not running waits
    /// for its owner, however long.
    ///
    /// **Falsification:** wait for an owner after every failure and the
    /// first case does not end; re-check after every failure and the second
    /// ends.
    #[tokio::test(start_paused = true)]
    async fn only_a_failure_of_a_running_networkd_is_read_again_on_a_timer() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![
                Err(anyhow::anyhow!("ListLinks: call timeout")),
                Ok(vec![managed("eth0")]),
            ],
            NETWORKD_RECHECK * 3,
        )
        .await;
        assert_eq!(taken, Some(vec!["eth0".to_owned()]));
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "read"
            ]
        );
        assert_eq!(started.elapsed(), NETWORKD_RECHECK);

        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![not_running(), Ok(vec![managed("eth0")])],
            NETWORKD_RECHECK * 10,
        )
        .await;
        assert_eq!(taken, None, "networkd not running is not polled");
        assert_eq!(log, ["subscribe", "rule installed", "read", "nm has owner"]);
    }

    /// Only undecided readings back off: a read networkd failed to answer is
    /// read again after [`NETWORKD_RECHECK`] every time, as before the
    /// back-off, and the readings after it are timed from a count it did not
    /// change (#1688, the #1706 review's LOW-1).
    ///
    /// - Four failed reads, then an answer: the answer is read at 40 s.
    /// - Three failed reads, then a `pending` link from a networkd that has
    ///   just come up, then a managed one: the managed reading is at 40 s,
    ///   since the failures did not count towards the pending link's wait.
    /// - Four undecided readings (the fourth waits a minute), a failed read
    ///   at 90 s, an undecided one at 100 s and a managed one: the failed read
    ///   waits 10 s, and the undecided reading after it a minute, at 160 s,
    ///   because a failed read neither adds to the count nor ends it.
    ///
    /// **Falsification:** back failed reads off too (time them by the count
    /// and add them to it, as the back-off first did) and the three cases
    /// end at 90 s, 90 s and 210 s; reset the count on a failed read and the
    /// third ends at 110 s.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_is_read_again_after_the_first_interval() {
        let failed = || Err(anyhow::anyhow!("ListLinks: call timeout"));
        let undecided = || Ok(vec![unmanaged("lo"), pending("eth0")]);
        let settled = || Ok(vec![unmanaged("lo"), managed("eth0")]);
        for (case, reads, ends_at) in [
            (
                "four failed reads, then an answer",
                vec![failed(), failed(), failed(), failed(), settled()],
                40,
            ),
            (
                "three failed reads, then a pending link",
                vec![failed(), failed(), failed(), undecided(), settled()],
                40,
            ),
            (
                "a failed read among undecided readings",
                vec![
                    undecided(),
                    undecided(),
                    undecided(),
                    undecided(),
                    failed(),
                    undecided(),
                    settled(),
                ],
                160,
            ),
        ] {
            let started = tokio::time::Instant::now();
            let (taken, _log) = drive_takeover(
                LinkBackend::NetworkManager,
                Vec::new(),
                reads,
                NETWORKD_RECHECK_SLOW * 10,
            )
            .await;
            assert_eq!(
                taken,
                Some(vec!["lo".to_owned(), "eth0".to_owned()]),
                "{case}"
            );
            assert_eq!(started.elapsed(), Duration::from_secs(ends_at), "{case}");
        }
    }

    /// Which backends a reading networkd answered replaces, by what
    /// [`networkd_manages`] says of it, as a table.
    ///
    /// **Falsification:** take over from `NetworkManager` on any answer and
    /// the `No` and `NotYet` rows fail; require a managed link from no source
    /// and the last two `None` rows do.
    #[test]
    fn the_takeover_rule() {
        assert!(takes_over(LinkBackend::NetworkManager, Manages::Yes));
        assert!(!takes_over(LinkBackend::NetworkManager, Manages::No));
        assert!(!takes_over(LinkBackend::NetworkManager, Manages::NotYet));
        assert!(takes_over(LinkBackend::None, Manages::Yes));
        assert!(takes_over(LinkBackend::None, Manages::No));
        assert!(takes_over(LinkBackend::None, Manages::NotYet));
        assert!(!takes_over(LinkBackend::Networkd, Manages::Yes));
    }

    // --- a NetworkManager that stops while it has the list (#1718 review) ---

    /// `items`, each yielded so many seconds after the start (paused time).
    fn at_seconds(items: Vec<(u64, SignalItem)>) -> impl Stream<Item = SignalItem> {
        let started = tokio::time::Instant::now();
        futures_util::stream::iter(items).then(move |(secs, item)| async move {
            tokio::time::sleep_until(started + Duration::from_secs(secs)).await;
            item
        })
    }

    const NM_LOST: (&str, &str, &str) = (NM_NAME, ":1.20", "");

    /// From `NetworkManager`, `NetworkManager` losing its name for good
    /// gives the list to networkd: [`NETWORKD_STOP_GRACE`] after the loss
    /// networkd is read, and a networkd that manages nothing is taken, by
    /// the rule from no source. One that is not running then is taken on its
    /// next answer, once it gains an owner (#1718 review, MED).
    ///
    /// **Falsification:** leave `NetworkManager`'s name out of the takeover
    /// watch (no `NmName` step on `NmLost`) and neither case ends; read
    /// networkd at the loss (no grace) and the first ends at 30 s; keep the
    /// `NetworkManager` rule once it is gone and neither ends.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_stops_for_good_gives_the_list_to_networkd() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            at_seconds(vec![sign(30, NM_LOST)]),
            vec![Ok(idle()), Ok(idle())],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&idle())), "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "org.freedesktop.NetworkManager lost",
                "read",
            ]
        );
        assert_eq!(started.elapsed(), Duration::from_secs(40));

        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            at_seconds(vec![sign(30, NM_LOST), sign(60, BACK)]),
            vec![Ok(idle()), not_running(), Ok(idle())],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&idle())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(60), "{log:?}");
    }

    /// A `NetworkManager` that takes its name back within the grace period
    /// was restarted: networkd is not read, and the list stays (#1718
    /// review, MED). One back after the grace period puts the
    /// `NetworkManager` rule back: an idle networkd read after that is left
    /// alone, and only one that manages a link takes over.
    ///
    /// **Falsification:** let `NetworkManager` taking its name back not end
    /// the grace period and the first case reads networkd at 40 s and ends
    /// there; keep the rule from no source once `NetworkManager` is back and
    /// the second ends at 60 s.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_restarted_within_the_grace_period_keeps_the_list() {
        // Past the end of the grace period and short of the idle re-read a
        // minute after the first read (#1722), which reads networkd for a
        // reason of its own.
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            at_seconds(vec![sign(30, NM_LOST), sign(32, NM_STARTS)]),
            vec![Ok(idle())],
            NETWORKD_STOP_GRACE * 5,
        )
        .await;
        assert_eq!(taken, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "org.freedesktop.NetworkManager lost",
                "org.freedesktop.NetworkManager owned",
            ]
        );

        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            at_seconds(vec![
                sign(30, NM_LOST),
                sign(45, NM_STARTS),
                sign(60, BACK),
                sign(90, BACK),
            ]),
            vec![Ok(idle()), not_running(), Ok(idle()), Ok(managing())],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&managing())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(90), "{log:?}");
    }

    /// A `NetworkManager` that loses its name (30 s), takes it back (32 s)
    /// and loses it again (35 s) has its grace period run from the last
    /// loss: networkd is read at 45 s, not 40 s. It was back in between, so
    /// the first loss was a restart, and the second is a new one (the #1718
    /// re-review's flap test, made permanent).
    ///
    /// **Falsification:** time the grace period from the first loss (keep
    /// the first `until` across a return) and networkd is read at 40 s.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_flaps_has_its_grace_period_from_the_last_loss() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            at_seconds(vec![
                sign(30, NM_LOST),
                sign(32, NM_STARTS),
                sign(35, NM_LOST),
            ]),
            vec![Ok(idle()), Ok(idle())],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&idle())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(45), "{log:?}");
    }

    /// networkd's own watch from no source ([`LinkBackend::None`]) has no
    /// `NetworkManager` to keep the list for, so it does not follow
    /// `NetworkManager`'s name: a loss there starts no grace period, and
    /// nothing is read at its end. The guard on the `NmLost`/`NmOwned` arm
    /// of `takeover_reading`'s wait is what says so; without it the rule is
    /// unchanged (`NmName::rule` ignores `nm` from no source), but networkd
    /// is read again 10 s after every such loss, for nothing (the #1718
    /// re-review found the guard unpinned).
    ///
    /// **Falsification:** drop the `from == LinkBackend::NetworkManager`
    /// guard and the record has a second read, 10 s after the loss.
    #[tokio::test(start_paused = true)]
    async fn from_no_source_networkmanagers_name_is_not_followed() {
        let (taken, log) = drive_takeover_over(
            LinkBackend::None,
            at_seconds(vec![sign(30, NM_STARTS), sign(31, NM_LOST)]),
            vec![not_running(), not_running()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "org.freedesktop.NetworkManager owned",
                "org.freedesktop.NetworkManager lost",
            ]
        );
    }

    /// The grace period and an undecided reading's re-check run side by
    /// side, and whichever ends first ends the wait: the grace period that
    /// ends between two re-reads is read at its end, with the rule from no
    /// source, which takes an undecided reading too (#1718 review, MED).
    ///
    /// **Falsification:** wait out the re-check alone and the watch reads
    /// at 20 s instead of 15 s.
    #[tokio::test(start_paused = true)]
    async fn the_grace_period_and_a_re_check_run_side_by_side() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_over(
            LinkBackend::NetworkManager,
            at_seconds(vec![sign(5, NM_LOST)]),
            vec![Ok(undecided()), Ok(undecided()), Ok(undecided())],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&undecided())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(15), "{log:?}");
        assert_eq!(log.iter().filter(|l| *l == "read").count(), 3, "{log:?}");
    }

    /// A `NetworkManager` that gave its name up before the takeover watch's
    /// rule was in place (it answered the read that took the list and left
    /// at once, or left between the switch and the rule) sent its owner
    /// change to nobody, so no `NmLost` reaches the watch. The watch asks
    /// the bus once, after its rule is in place (here at 3 s) and its first
    /// read: no owner starts the grace period there, and at its end networkd
    /// is read and takes the list by the rule from no source (#1718
    /// re-review, LOW 2). A `NetworkManager` that holds its name, or that
    /// the bus could not say about, keeps the list, as before the question.
    ///
    /// **Falsification:** take `NetworkManager` to hold its name whatever
    /// the bus answers (the watch before the re-review) and the first case
    /// never ends; ask before the rule is in place and its record changes.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_gone_before_the_takeover_watchs_rule_gives_the_list_back() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_ruled(
            RuleIn::At(3),
            LinkBackend::NetworkManager,
            vec![Ok(false)],
            futures_util::stream::empty(),
            vec![Ok(idle()), Ok(idle())],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&idle())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(13), "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @3s",
                "read",
                "nm has owner",
                "read"
            ]
        );

        for answer in [Ok(true), Err(timed_out())] {
            let case = format!("{answer:?}");
            // Past where a grace period from the question would end, and
            // short of the idle re-read a minute after the first read
            // (#1722).
            let (taken, log) = drive_takeover_ruled(
                RuleIn::Now,
                LinkBackend::NetworkManager,
                vec![answer],
                futures_util::stream::empty(),
                vec![Ok(idle())],
                NETWORKD_STOP_GRACE * 5,
            )
            .await;
            assert_eq!(taken, None, "{case}: {log:?}");
            assert_eq!(
                log,
                ["subscribe", "rule installed", "read", "nm has owner"],
                "{case}"
            );
        }

        // From no source there is no `NetworkManager` to ask about.
        let (_, log) = drive_takeover_ruled(
            RuleIn::Now,
            LinkBackend::None,
            vec![Ok(false)],
            futures_util::stream::empty(),
            vec![not_running()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(log, ["subscribe", "rule installed", "read"]);
    }

    /// [`takeover_reading`] from `NetworkManager` over `items`, each yielded
    /// so many milliseconds after the start, and `reads` that each answer
    /// once the time they take is out (paused time). Returns what it took
    /// over with and when, if it did within `budget`, and the millisecond
    /// each read was made at.
    async fn drive_takeover_timed(
        items: Vec<(u64, SignalItem)>,
        reads: Vec<(Duration, Result<Vec<NetworkdLink>>)>,
        budget: Duration,
    ) -> (Option<(Vec<String>, Duration)>, Vec<u128>) {
        drive_takeover_timed_ruled(RuleIn::Now, items, reads, budget).await
    }

    /// [`drive_takeover_timed`] on a bus that installs the watch's rule when
    /// `rule` says (#1710).
    async fn drive_takeover_timed_ruled(
        rule: RuleIn,
        items: Vec<(u64, SignalItem)>,
        reads: Vec<(Duration, Result<Vec<NetworkdLink>>)>,
        budget: Duration,
    ) -> (Option<(Vec<String>, Duration)>, Vec<u128>) {
        let started = tokio::time::Instant::now();
        let log = std::cell::RefCell::new(Vec::new());
        let made = std::cell::RefCell::new(Vec::new());
        let reads = std::cell::RefCell::new(std::collections::VecDeque::from(reads));
        let items = futures_util::stream::iter(items)
            .then(move |(ms, item)| async move {
                tokio::time::sleep_until(started + Duration::from_millis(ms)).await;
                item
            })
            .chain(futures_util::stream::pending());
        let taken = tokio::time::timeout(
            budget,
            takeover_reading(
                LinkBackend::NetworkManager,
                || (Recording(&log, rule, started), Box::pin(items)),
                || {
                    made.borrow_mut().push(started.elapsed().as_millis());
                    let (took, reading) = reads.borrow_mut().pop_front().expect("a scripted read");
                    async move {
                        tokio::time::sleep(took).await;
                        reading
                    }
                },
                || async { Ok(true) },
                recheck_after,
                NETWORKD_STOP_GRACE,
            ),
        )
        .await
        .ok()
        .map(|links| (names(&links), started.elapsed()));
        (taken, made.into_inner())
    }

    /// `NetworkManager` lost at 30 s takes its name back at 40.5 s, while
    /// networkd's read at the end of the grace period (40 s, answering at
    /// 41 s) is in flight. The watch sees it before it judges that reading,
    /// so the reading is judged by the `NetworkManager` rule again, and the
    /// idle networkd does not take the list (#1718 re-review, the scratch
    /// test S3). Until the re-review the read was awaited alone and judged
    /// by the rule from no source, so the list went to networkd at 41 s and
    /// came back on the stop watch's first read: one bounce.
    ///
    /// networkd changing hands while that read is in flight (40.5 s) drops
    /// it, since its answer may be stale, and reads again at once: a
    /// networkd that was not running when the dropped read went out is
    /// taken when the new read finds it, at 41.5 s.
    ///
    /// **Falsification:** await the read alone again (`read().await`
    /// whatever `nm` is) and the first case ends at 41 s, and the second
    /// reads again only at 41 s, ending at 42 s; keep the in-flight read
    /// on a networkd sign and the second case waits for a sign that has
    /// passed.
    #[tokio::test(start_paused = true)]
    async fn networkmanager_back_during_the_read_at_the_end_of_the_grace_period_keeps_the_list() {
        // Short of the idle re-read a minute after the reading that answers
        // at 41 s (#1722).
        let (taken, made) = drive_takeover_timed(
            vec![(30_000, sign(0, NM_LOST).1), (40_500, sign(0, NM_STARTS).1)],
            vec![
                (Duration::ZERO, Ok(idle())),
                (Duration::from_secs(1), Ok(idle())),
            ],
            NETWORKD_STOP_GRACE * 9,
        )
        .await;
        assert_eq!(
            taken, None,
            "an idle networkd took the list from a NetworkManager back since 40.5 s"
        );
        assert_eq!(made, [0, 40_000]);

        let (taken, made) = drive_takeover_timed(
            vec![(30_000, sign(0, NM_LOST).1), (40_500, sign(0, BACK).1)],
            vec![
                (Duration::ZERO, Ok(idle())),
                (Duration::from_secs(1), not_running()),
                (Duration::from_secs(1), Ok(idle())),
            ],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            taken,
            Some((names(&idle()), Duration::from_millis(41_500))),
            "{made:?}"
        );
        assert_eq!(made, [0, 40_000, 40_500]);
    }

    /// What the takeover watch knows of `NetworkManager`'s name, as a table,
    /// and the rule it judges a reading by (#1718 review, MED), and where
    /// the bus's answer to a question leaves it, from wherever the watch is
    /// (its re-review, LOW 2; #1710).
    ///
    /// **Falsification:** each arm of `NmName::on_sign`, `NmName::rule` and
    /// `NmName::after_asking` changed fails its row here.
    #[test]
    fn what_the_takeover_watch_knows_of_networkmanager() {
        use OwnerSign::{Hole, NetworkdLost, NetworkdOwned, NmLost, NmOwned};
        let now = tokio::time::Instant::now();
        let grace = NETWORKD_STOP_GRACE;
        let lost = NmName::Lost { until: now + grace };
        let later = now + Duration::from_secs(3);
        for (from, sign, to) in [
            (
                NmName::Held,
                NmLost,
                NmName::Lost {
                    until: later + grace,
                },
            ),
            (NmName::Held, NmOwned, NmName::Held),
            (NmName::Held, NetworkdOwned, NmName::Held),
            (lost, NmLost, lost),
            (lost, NmOwned, NmName::Held),
            (lost, NetworkdLost, lost),
            (lost, Hole, lost),
            (NmName::Gone, NmOwned, NmName::Held),
            (NmName::Gone, NmLost, NmName::Gone),
            (NmName::Gone, NetworkdOwned, NmName::Gone),
        ] {
            assert_eq!(from.on_sign(sign, later, grace), to, "{from:?} + {sign:?}");
        }
        for (nm, from, rule) in [
            (
                NmName::Held,
                LinkBackend::NetworkManager,
                LinkBackend::NetworkManager,
            ),
            (
                lost,
                LinkBackend::NetworkManager,
                LinkBackend::NetworkManager,
            ),
            (NmName::Gone, LinkBackend::NetworkManager, LinkBackend::None),
            (NmName::Gone, LinkBackend::None, LinkBackend::None),
        ] {
            assert_eq!(nm.rule(from), rule, "{nm:?} from {from:?}");
        }
        for (from, answer, to) in [
            (
                NmName::Held,
                Ok(false),
                NmName::Lost {
                    until: later + grace,
                },
            ),
            (NmName::Held, Ok(true), NmName::Held),
            (NmName::Held, Err(timed_out()), NmName::Held),
            // Since #1710 the watch asks wherever it is: an owner is one
            // back unseen, and no owner says nothing new.
            (lost, Ok(true), NmName::Held),
            (lost, Ok(false), lost),
            (lost, Err(timed_out()), lost),
            (NmName::Gone, Ok(true), NmName::Held),
            (NmName::Gone, Ok(false), NmName::Gone),
            (NmName::Gone, Err(timed_out()), NmName::Gone),
        ] {
            assert_eq!(
                from.after_asking(&answer, later, grace),
                to,
                "{from:?} asked: {answer:?}"
            );
        }
    }

    /// The start-up probe's verdict once networkd has not claimed the host,
    /// arm by arm: `NetworkManager` present wins; with it absent an answering
    /// networkd is kept and an unreachable one leaves no source; with the
    /// `NetworkManager` probe inconclusive (#607) an answering networkd is
    /// kept, which is the one way a networkd managing none of its links is
    /// picked on a host that may run `NetworkManager` (#1688), and an
    /// unreachable one falls back to `NetworkManager`.
    ///
    /// **Falsification:** send the inconclusive probe to `NetworkManager`
    /// whatever networkd did and the answered-and-inconclusive row fails;
    /// read the inconclusive probe as no `NetworkManager` and the
    /// unreachable-and-inconclusive row reads `None`, #607's latch.
    #[test]
    fn the_probe_without_a_managing_networkd() {
        let inconclusive = || {
            Err(crate::wifi_backend::ProbeError::ListNames(
                "org.freedesktop.DBus.Error.Timeout".to_owned(),
            ))
        };
        for (networkd_answered, nm, want) in [
            (
                true,
                Ok(BackendChoice::NetworkManager),
                LinkBackend::NetworkManager,
            ),
            (
                false,
                Ok(BackendChoice::NetworkManager),
                LinkBackend::NetworkManager,
            ),
            (true, Ok(BackendChoice::None), LinkBackend::Networkd),
            (true, Ok(BackendChoice::Iwd), LinkBackend::Networkd),
            (false, Ok(BackendChoice::None), LinkBackend::None),
            (false, Ok(BackendChoice::Iwd), LinkBackend::None),
            (true, inconclusive(), LinkBackend::Networkd),
            (false, inconclusive(), LinkBackend::NetworkManager),
        ] {
            assert_eq!(
                backend_without_a_managing_networkd(networkd_answered, &nm),
                want,
                "networkd answered: {networkd_answered}, NetworkManager probe: {nm:?}"
            );
        }
    }

    // --- a networkd that stops mid-session (#1688) ---

    const NM_NAME: &str = crate::wifi_backend::NM_BUS_NAME;

    /// What the scripted `NetworkManager` read answers, after `took` (paused
    /// time): the names of its links, or an error.
    type NmRead = (Duration, Result<Vec<String>, hytte_bus::BusError>);

    fn nm_links() -> NmRead {
        (Duration::ZERO, Ok(vec!["nm0".to_owned()]))
    }

    fn nm_not_running() -> NmRead {
        (
            Duration::ZERO,
            Err(refused("org.freedesktop.DBus.Error.NameHasNoOwner")),
        )
    }

    fn timed_out() -> hytte_bus::BusError {
        hytte_bus::BusError::Timeout {
            reason: "call timeout".to_owned(),
        }
    }

    /// Run [`fallback_reading`] with [`NETWORKD_STOP_GRACE`] over `items`,
    /// each yielded so many seconds after the start (paused time), the
    /// scripted answers to the owner question (`owner`) and the scripted
    /// `NetworkManager` reads (`nm`), on a networkd whose first read, made
    /// when the watch starts, finds it managing a link (#1718 review: the
    /// watch asked for networkd's owner there before). Records the
    /// subscription, each item the watch takes off the stream (by the name it
    /// is about), and each question and read with the second it was made at,
    /// that first read as `first read of networkd`. Returns the reading
    /// it ended with and when, or `None` if it did not end within `budget`,
    /// and the record.
    async fn drive_fallback(
        items: Vec<(u64, SignalItem)>,
        owner: Vec<Result<bool, hytte_bus::BusError>>,
        nm: Vec<NmRead>,
        budget: Duration,
    ) -> (Option<(Vec<String>, Duration)>, Vec<String>) {
        drive_fallback_ruled(RuleIn::Now, items, owner, nm, budget).await
    }

    /// [`drive_fallback`] on a bus that installs the watch's rule when
    /// `rule` says (#1713 review, LOW-3). Every test through here ends, if
    /// it ends, on a networkd that stopped, and networkd, whenever it is read
    /// (once it is back, #1718 review), manages a link.
    async fn drive_fallback_ruled(
        rule: RuleIn,
        items: Vec<(u64, SignalItem)>,
        owner: Vec<Result<bool, hytte_bus::BusError>>,
        nm: Vec<NmRead>,
        budget: Duration,
    ) -> (Option<(Vec<String>, Duration)>, Vec<String>) {
        let (ended, log) =
            drive_fallback_over(rule, items, Ok(managing()), owner, None, nm, budget).await;
        let ended = ended.map(|(handover, links, at)| {
            assert_eq!(handover, Handover::Stopped, "{log:?}");
            (links, at)
        });
        (ended, log)
    }

    /// [`drive_fallback`] with the scripted reads of networkd's links after
    /// the first (`networkd`), which `NetworkManager` taking its name starts
    /// (#1688),
    /// each recorded with the second it was made at, and what the watch ended
    /// with including its [`Handover`].
    async fn drive_fallback_with_networkd(
        items: Vec<(u64, SignalItem)>,
        owner: Vec<Result<bool, hytte_bus::BusError>>,
        networkd: Vec<Result<Vec<NetworkdLink>>>,
        nm: Vec<NmRead>,
        budget: Duration,
    ) -> (Option<(Handover, Vec<String>, Duration)>, Vec<String>) {
        drive_fallback_over(
            RuleIn::Now,
            items,
            Ok(managing()),
            owner,
            Some(networkd),
            nm,
            budget,
        )
        .await
    }

    /// The harness under [`drive_fallback_ruled`] and
    /// [`drive_fallback_with_networkd`], with the first read of networkd's
    /// links, made when the watch starts, answering `start`. With `networkd`
    /// `None`, every read after it answers [`managing`]. `listen`'s poll
    /// sends no verdict, and the bus answers that `NetworkManager` has no
    /// owner whenever the watch asks ([`drive_fallback_beside`] scripts
    /// both).
    async fn drive_fallback_over(
        rule: RuleIn,
        items: Vec<(u64, SignalItem)>,
        start: Result<Vec<NetworkdLink>>,
        owner: Vec<Result<bool, hytte_bus::BusError>>,
        networkd: Option<Vec<Result<Vec<NetworkdLink>>>>,
        nm: Vec<NmRead>,
        budget: Duration,
    ) -> (Option<(Handover, Vec<String>, Duration)>, Vec<String>) {
        let script = StopScript {
            rule,
            items,
            start,
            owner,
            verdicts: Vec::new(),
            nm_owner: Vec::new(),
            networkd,
            nm,
        };
        drive_fallback_beside(script, budget).await
    }

    /// What [`drive_fallback_beside`] runs the stop watch on.
    struct StopScript {
        /// When the bus installs the watch's rule.
        rule: RuleIn,
        /// The subscription's items, each so many seconds after the start.
        items: Vec<(u64, SignalItem)>,
        /// The first read of networkd's links, made when the watch starts.
        start: Result<Vec<NetworkdLink>>,
        /// The answers to whether networkd's name has an owner.
        owner: Vec<Result<bool, hytte_bus::BusError>>,
        /// What `listen`'s poll says networkd manages (#1726), each so many
        /// seconds after the start, sent as `refresh` sends it
        /// ([`send_verdict`]). Two at the same second are sent with nothing
        /// awaited between them, so the watch sees only the second.
        verdicts: Vec<(u64, Manages)>,
        /// The answers to whether `NetworkManager`'s has one (#1726), in
        /// order: `false` once these are out, so a test that says nothing
        /// runs with no `NetworkManager`.
        nm_owner: Vec<Result<bool, hytte_bus::BusError>>,
        /// The reads of networkd's links after the first: with `None`, each
        /// answers [`managing`], and with a script, a read past it fails.
        networkd: Option<Vec<Result<Vec<NetworkdLink>>>>,
        /// The reads of `NetworkManager`.
        nm: Vec<NmRead>,
    }

    /// [`drive_fallback_over`] with `listen`'s verdicts and the answers to
    /// whether `NetworkManager`'s name has an owner scripted too (#1726),
    /// each verdict recorded as `verdict <manages>` and each question as
    /// `nm has owner`, with the second it was sent or asked at. The verdicts
    /// are sent beside the watch, as `until_networkd_stops` runs it beside
    /// `listen`, and the watch is polled first.
    async fn drive_fallback_beside(
        script: StopScript,
        budget: Duration,
    ) -> (Option<(Handover, Vec<String>, Duration)>, Vec<String>) {
        let StopScript {
            rule,
            items,
            start,
            owner,
            verdicts,
            nm_owner,
            networkd,
            nm,
        } = script;
        let started = tokio::time::Instant::now();
        let at = move || started.elapsed().as_secs();
        let log = std::cell::RefCell::new(Vec::new());
        let owner = std::cell::RefCell::new(std::collections::VecDeque::from(owner));
        let nm_owner = std::cell::RefCell::new(std::collections::VecDeque::from(nm_owner));
        let start = std::cell::RefCell::new(Some(start));
        let scripted = networkd.is_some();
        let networkd = std::cell::RefCell::new(std::collections::VecDeque::from(
            networkd.unwrap_or_default(),
        ));
        let nm = std::cell::RefCell::new(std::collections::VecDeque::from(nm));
        let (verdict_out, verdict) = tokio::sync::watch::channel(Manages::Yes);
        let send = send_verdicts(verdicts, &verdict_out, &log, started);
        let items = futures_util::stream::iter(items)
            .then(move |(secs, item)| async move {
                tokio::time::sleep_until(started + Duration::from_secs(secs)).await;
                item
            })
            .chain(futures_util::stream::pending())
            .inspect(|item| {
                log.borrow_mut().push(match item {
                    SignalItem::Event(evt) => {
                        let (name, _, new) = evt
                            .body
                            .body()
                            .deserialize::<(String, String, String)>()
                            .expect("a NameOwnerChanged body");
                        format!("{name} {}", if new.is_empty() { "lost" } else { "owned" })
                    }
                    SignalItem::Resubscribed | SignalItem::Lagged { .. } => "marker".to_owned(),
                });
            });
        let watch = fallback_reading(
            || {
                log.borrow_mut().push("subscribe".to_owned());
                (Recording(&log, rule, started), Box::pin(items))
            },
            || {
                log.borrow_mut().push(format!("has owner @{}s", at()));
                let answer = owner.borrow_mut().pop_front().expect("a scripted answer");
                async move { answer }
            },
            || {
                log.borrow_mut().push(format!("nm has owner @{}s", at()));
                let answer = nm_owner.borrow_mut().pop_front().unwrap_or(Ok(false));
                async move { answer }
            },
            verdict,
            || {
                if let Some(start) = start.borrow_mut().take() {
                    log.borrow_mut()
                        .push(format!("first read of networkd @{}s", at()));
                    return std::future::ready(start);
                }
                log.borrow_mut().push(format!("read networkd @{}s", at()));
                let reading = networkd.borrow_mut().pop_front().unwrap_or_else(|| {
                    assert!(!scripted, "a scripted networkd read");
                    Ok(managing())
                });
                std::future::ready(reading)
            },
            || {
                log.borrow_mut().push(format!("read nm @{}s", at()));
                let (took, reading) = nm.borrow_mut().pop_front().expect("a scripted read");
                async move {
                    tokio::time::sleep(took).await;
                    reading
                }
            },
            NETWORKD_STOP_GRACE,
        );
        let beside = async {
            tokio::select! {
                biased;
                ended = watch => ended,
                () = send => unreachable!("the verdicts end pending"),
            }
        };
        let ended = tokio::time::timeout(budget, beside)
            .await
            .ok()
            .map(|(handover, links)| (handover, links, started.elapsed()));
        (ended, log.into_inner())
    }

    /// Send `verdicts` on `out` as `refresh` sends them ([`send_verdict`]),
    /// each so many seconds after `started`, recording each in `log`, and
    /// then wait forever, as `listen` does not return. Two at the same second
    /// are sent with nothing awaited between them.
    async fn send_verdicts(
        verdicts: Vec<(u64, Manages)>,
        out: &tokio::sync::watch::Sender<Manages>,
        log: &std::cell::RefCell<Vec<String>>,
        started: tokio::time::Instant,
    ) {
        for (secs, manages) in verdicts {
            let due = started + Duration::from_secs(secs);
            if tokio::time::Instant::now() < due {
                tokio::time::sleep_until(due).await;
            }
            log.borrow_mut()
                .push(format!("verdict {manages:?} @{secs}s"));
            send_verdict(out, manages);
        }
        std::future::pending::<()>().await;
    }

    const LOST: (&str, &str, &str) = (NETWORKD_NAME, ":1.4", "");
    const BACK: (&str, &str, &str) = (NETWORKD_NAME, "", ":1.9");

    fn sign(at: u64, (name, old, new): (&str, &str, &str)) -> (u64, SignalItem) {
        (at, noc_item(name, old, new))
    }

    /// networkd losing its name is not acted on at once: `NetworkManager` is
    /// read [`NETWORKD_STOP_GRACE`] later, and that reading is what the watch
    /// ends with.
    ///
    /// **Falsification:** read `NetworkManager` as soon as networkd loses its
    /// name (no grace) and the read is at 30 s.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_that_stops_is_replaced_after_the_grace_period() {
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST)],
            Vec::new(),
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(40)))
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "read nm @40s",
            ]
        );
    }

    /// A networkd that takes its name back within the grace period is a
    /// restart, not a stop: `NetworkManager` is not read. It is read once it
    /// is back (#1718 review), and here manages a link, so it is kept. A later loss starts
    /// a grace period of its own. An owner that hands the name straight to a
    /// new one (old and new both set) never left it.
    ///
    /// **Falsification:** let networkd's owner not end the grace period (keep
    /// `Stopped` on `NetworkdOwned`) and `NetworkManager` is read at 40 s;
    /// drop the grace and it is read at 30 s; read a handover as a loss and
    /// the second case reads it.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_back_within_the_grace_period_is_kept() {
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST), sign(31, BACK), sign(100, LOST)],
            Vec::new(),
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(110)))
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "org.freedesktop.network1 owned",
                "read networkd @31s",
                "org.freedesktop.network1 lost",
                "read nm @110s",
            ]
        );

        let (ended, log) = drive_fallback(
            vec![sign(30, (NETWORKD_NAME, ":1.4", ":1.9"))],
            Vec::new(),
            Vec::new(),
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "a handover read NetworkManager: {log:?}");
    }

    /// A networkd that has no owner by the time the watch has its rule
    /// (it stopped between the seed and the subscription) starts the grace
    /// period at the first read, which finds it not running.
    ///
    /// **Falsification:** wait for a loss whatever the first read says
    /// (start in `Running`) and the watch does not end.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_gone_by_the_subscription_is_replaced_after_the_grace_period() {
        let (ended, log) = drive_fallback_over(
            RuleIn::Now,
            Vec::new(),
            not_running(),
            Vec::new(),
            None,
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                NETWORKD_STOP_GRACE
            ))
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "read nm @10s"
            ]
        );
    }

    /// With `NetworkManager` not running, networkd's links are kept and the
    /// watch waits, with no timer, for one of the two to take its name: a
    /// `NetworkManager` that starts is read at once (its grace period is
    /// over), and a networkd that comes back is read and, managing a link,
    /// is the source again, so a later loss waits a grace period of its own.
    ///
    /// **Falsification:** ignore `NetworkManager` gaining its name and the
    /// first case does not end; read "not running" as a failed read (read
    /// again 10 s later) and it ends at 50 s; ignore networkd coming back
    /// while `NetworkManager` is absent and the second case does not end.
    #[tokio::test(start_paused = true)]
    async fn with_networkmanager_not_running_the_watch_waits_for_either() {
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST), sign(100, (NM_NAME, "", ":1.20"))],
            Vec::new(),
            vec![nm_not_running(), nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(100)))
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "read nm @40s",
                "org.freedesktop.NetworkManager owned",
                "read nm @100s",
            ]
        );

        let (ended, log) = drive_fallback(
            vec![sign(30, LOST), sign(60, BACK), sign(200, LOST)],
            Vec::new(),
            vec![nm_not_running(), nm_links()],
            NETWORKD_STOP_GRACE * 30,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(210)))
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "read nm @40s",
                "org.freedesktop.network1 owned",
                "read networkd @60s",
                "org.freedesktop.network1 lost",
                "read nm @210s",
            ]
        );
    }

    /// A `NetworkManager` that is running and fails to answer is read again
    /// [`NETWORKD_RECHECK`] later, every time.
    ///
    /// **Falsification:** wait for a sign after every failed read (as for
    /// "not running") and the watch does not end.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_fails_to_answer_is_read_again() {
        let failed = || (Duration::ZERO, Err(timed_out()));
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST)],
            Vec::new(),
            vec![failed(), failed(), nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(60)))
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read nm"))
                .collect::<Vec<_>>(),
            ["read nm @40s", "read nm @50s", "read nm @60s"]
        );
    }

    /// A running `NetworkManager` that keeps failing to answer is said once
    /// at `warn!`, not every 10 s, and its answer once at `info!`; networkd
    /// coming back in between ends the story, so a failure after its next
    /// stop is said again (#1713 review).
    ///
    /// **Falsification:** warn on every failed read and three warnings are
    /// recorded; keep the latch across networkd's return and one is.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_keeps_failing_is_said_once_per_stop() {
        let failed = || (Duration::ZERO, Err(timed_out()));
        let (captured, _guard) = hytte_config::test_support::capture();
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST), sign(45, BACK), sign(100, LOST)],
            Vec::new(),
            vec![failed(), failed(), failed(), nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(130))),
            "{log:?}"
        );
        let warnings = captured.warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings.iter().all(|w| w.contains("failed to answer")),
            "{warnings:?}"
        );
        let infos = captured.messages_at(tracing::Level::INFO);
        assert_eq!(
            infos
                .iter()
                .filter(|m| m.contains("NetworkManager answers again"))
                .count(),
            1,
            "{infos:?}"
        );
    }

    /// A marker is a hole an owner change may have fallen into. Wherever the
    /// watch is, it reads networkd's links, as a check (#1718 review, LOW-3;
    /// its re-review, LOW 1, for a networkd that is away): a networkd gone by
    /// then starts a grace period from that read; one that manages a link is
    /// waited on as before; one that manages nothing is a networkd beside
    /// which a `NetworkManager` may have started inside the hole, so
    /// `NetworkManager` is read and takes the list. The bus is never asked
    /// for networkd's owner: the read answers that.
    ///
    /// **Falsification:** ignore markers and the first case does not end;
    /// send a hole while networkd runs to `Ask` (the rule before the review)
    /// and the first three cases ask for an owner the script does not have;
    /// send a hole while networkd is away to `Ask` (the rule before the
    /// re-review) and the last case does.
    #[tokio::test(start_paused = true)]
    async fn a_hole_reads_networkd_wherever_the_watch_is() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![(20, SignalItem::Resubscribed)],
            Vec::new(),
            vec![not_running()],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(30)
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "marker",
                "read networkd @20s",
                "read nm @30s",
            ]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![(20, SignalItem::Lagged { skipped: 3 })],
            Vec::new(),
            vec![Ok(managing())],
            Vec::new(),
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log[2..],
            ["first read of networkd @0s", "marker", "read networkd @20s"]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![(20, SignalItem::Resubscribed)],
            Vec::new(),
            vec![Ok(idle())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(20)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @20s", "read nm @20s"]
        );

        // A hole while networkd is away reads it too, and a networkd still
        // away starts a new grace period from that read: `NetworkManager` is
        // read 10 s after the hole, not after the loss.
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, LOST), (35, SignalItem::Resubscribed)],
            Vec::new(),
            vec![not_running()],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(45)
            )),
            "{log:?}"
        );
        assert_eq!(
            log[2..],
            [
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "marker",
                "read networkd @35s",
                "read nm @45s",
            ]
        );
    }

    /// networkd stops (30 s), `NetworkManager` starts in its restart gap
    /// (31 s), and networkd comes back managing nothing (32 s), but its
    /// owner change falls into a hole in the subscription. The hole reads
    /// networkd, finds it back and managing nothing, and `NetworkManager`
    /// takes the list at 32 s, as it does when networkd's return is seen
    /// (the control). Until the #1718 re-review (LOW 1) the hole asked for
    /// networkd's owner, which the bus answered `true`, and the watch went
    /// back to `Running` with networkd unread: the list stayed on a
    /// networkd that manages nothing, beside a running `NetworkManager`.
    /// The re-review's scratch test S1, made permanent.
    ///
    /// **Falsification:** send `(Stopped, Hole)` to `Ask` again and the hole
    /// case never ends: the bus answers that networkd has an owner, and
    /// neither networkd nor `NetworkManager` is read.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_back_inside_a_hole_after_a_stop_is_read() {
        for (case, back) in [
            ("control", sign(32, BACK).1),
            ("a hole", SignalItem::Resubscribed),
        ] {
            let (ended, log) = drive_fallback_with_networkd(
                vec![sign(30, LOST), sign(31, NM_STARTS), (32, back)],
                // What the bus would answer, were it asked.
                vec![Ok(true)],
                vec![Ok(idle())],
                vec![nm_links()],
                NETWORKD_STOP_GRACE * 20,
            )
            .await;
            assert_eq!(
                ended,
                Some((
                    Handover::ManagesNothing,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(32)
                )),
                "{case}: the list stayed on a networkd that manages nothing beside a running \
                 NetworkManager: {log:?}"
            );
            assert_eq!(
                log.iter()
                    .filter(|l| l.starts_with("read") || l.starts_with("has owner"))
                    .collect::<Vec<_>>(),
                ["read networkd @32s", "read nm @32s"],
                "{case}"
            );
        }
    }

    /// A networkd that takes its name back while `NetworkManager` is being
    /// read is kept: the read is dropped, not published, and networkd,
    /// read once it is back (#1718 review), manages a link.
    ///
    /// **Falsification:** await the read without the subscription beside it
    /// and the watch ends at 45 s with `NetworkManager`'s links.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_back_during_the_networkmanager_read_is_kept() {
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST), sign(41, BACK)],
            Vec::new(),
            vec![(Duration::from_secs(5), Ok(vec!["nm0".to_owned()]))],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "read nm @40s",
                "org.freedesktop.network1 owned",
                "read networkd @41s",
            ]
        );
    }

    /// `NetworkManager` giving its name up while it is read after networkd
    /// stopped is passed over (`next_sign`, `Fallback::takes_nm_loss`): the
    /// read in flight (40 s, 5 s long) is not dropped and sent again, and
    /// its own answer, here that `NetworkManager` is not running, is what
    /// the watch goes by. A sign there would change nothing but drop the
    /// read (#1718 review, LOW-2). The re-review found this filter pinned
    /// only by `real_bus`'s n11, on one run, and not by n12, whose resent
    /// read ends with the same count; this pins it under paused time.
    ///
    /// **Falsification:** let every step take `NetworkManager`'s loss
    /// (`takes_nm_loss` always true) and `NetworkManager` is read again at
    /// 42 s.
    #[tokio::test(start_paused = true)]
    async fn networkmanager_gone_while_it_is_read_after_a_stop_does_not_resend_the_read() {
        let (ended, log) = drive_fallback(
            vec![sign(30, LOST), sign(42, NM_LOST)],
            Vec::new(),
            vec![
                (
                    Duration::from_secs(5),
                    Err(refused("org.freedesktop.DBus.Error.NameHasNoOwner")),
                ),
                nm_not_running(),
            ],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "read nm @40s",
                "org.freedesktop.NetworkManager lost",
            ]
        );
    }

    /// On a bus that never installs the watch's rule, the first read goes
    /// out at the deadline ([`NETWORKD_RECHECK`]) without it, and while
    /// networkd runs its owner is asked every [`NETWORKD_RECHECK`] after
    /// that, since its loss cannot reach the watch: the answer that finds it
    /// gone starts the grace period, and `NetworkManager` is read at its end
    /// (#1713 review, LOW-3).
    ///
    /// A question the bus does not answer is asked again
    /// [`NETWORKD_RECHECK`] later (`Unsure`); until the #1718 re-review a
    /// hole while networkd was away asked it too, and its case pinned this.
    /// The end of the grace period asks once more, since without the rule
    /// a networkd back inside it reaches nobody (the #1738 review, LOW-2).
    ///
    /// **Falsification:** wait for the rule with no deadline and nothing is
    /// read (`["subscribe"]`); drop the timer from the `Running` wait and
    /// the record stops at the first read; never ask again after an
    /// unanswered question and the second case stops at its first question.
    #[tokio::test(start_paused = true)]
    async fn a_stop_watch_whose_rule_never_lands_asks_on_a_timer() {
        for (case, owner) in [
            ("answered", vec![Ok(true), Ok(false), Ok(false)]),
            (
                "unanswered first",
                vec![Err(timed_out()), Ok(false), Ok(false)],
            ),
        ] {
            let (ended, log) = drive_fallback_ruled(
                RuleIn::Never,
                Vec::new(),
                owner,
                vec![nm_links()],
                NETWORKD_STOP_GRACE * 20,
            )
            .await;
            assert_eq!(
                ended,
                Some((vec!["nm0".to_owned()], Duration::from_secs(40))),
                "{case}: {log:?}"
            );
            assert_eq!(
                log,
                [
                    "subscribe",
                    "first read of networkd @10s",
                    "has owner @20s",
                    "has owner @30s",
                    "has owner @40s",
                    "read nm @40s",
                ],
                "{case}"
            );
        }
    }

    /// A rule that lands after the deadline is a hole: an owner change
    /// before it reached nobody, so the watch reads networkd again at once
    /// (a hole while it runs, #1718 review) rather than ask at its next
    /// timer, and waits for signs from then on (#1713 review, LOW-3).
    ///
    /// **Falsification:** ignore the rule landing (`OwnerRule::with_rule`
    /// waiting for `next` alone) and the timer asks at 20 s, for an owner
    /// the script does not have.
    #[tokio::test(start_paused = true)]
    async fn a_stop_watchs_rule_that_lands_late_is_a_hole() {
        let (ended, log) = drive_fallback_over(
            RuleIn::At(15),
            Vec::new(),
            Ok(managing()),
            Vec::new(),
            Some(vec![not_running()]),
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(25)
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "first read of networkd @10s",
                "rule installed @15s",
                "read networkd @15s",
                "read nm @25s",
            ]
        );
    }

    /// A `NetworkManager` that is running already when the watch starts
    /// (it took its name between the start-up probe and the watch's rule,
    /// or an inconclusive probe kept networkd beside it) takes the list from
    /// a networkd that manages nothing at once: the watch's first read is
    /// judged as a check, so `NetworkManager` is read (#1718 review, LOW-3).
    /// Until the review the watch started by asking for networkd's owner,
    /// and such a `NetworkManager` waited for its next start. With none
    /// running, networkd stays the source.
    ///
    /// **Falsification:** start the watch with the owner question again (or
    /// judge the first read by anything but `Fallback::after_checking`) and
    /// the first case does not end.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_running_when_the_watch_starts_takes_the_list() {
        let (ended, log) = drive_fallback_over(
            RuleIn::Now,
            Vec::new(),
            Ok(idle()),
            Vec::new(),
            Some(Vec::new()),
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::ZERO
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "read nm @0s",
            ]
        );

        let (ended, log) = drive_fallback_over(
            RuleIn::Now,
            Vec::new(),
            Ok(idle()),
            Vec::new(),
            Some(Vec::new()),
            vec![nm_not_running()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "read nm @0s",
            ]
        );
    }

    /// A healthy start-up says nothing at `info!` or `warn!`: the stop
    /// watch's first read finds networkd managing a link, or managing
    /// nothing beside no `NetworkManager` (read, and found not running), and
    /// says so at `debug!` (#1718 re-review). Said as the steps of a check,
    /// those were "manages a link; keeping it as the link source", or
    /// "reading `NetworkManager` to take its place" and "`NetworkManager` is
    /// not running after all", on every start-up. The same steps after a
    /// `NetworkManager` start (30 s) are a check, and still said at `info!`.
    ///
    /// **Falsification:** say the first read's steps as any other step
    /// (`starting` never `true`) and the first two cases record `info!`
    /// lines; keep it `true` past the first sign and the third records one
    /// line, not three.
    #[tokio::test(start_paused = true)]
    async fn a_healthy_start_up_says_its_first_reading_at_debug() {
        for (case, start) in [("managing", managing()), ("idle", idle())] {
            let (captured, guard) = hytte_config::test_support::capture();
            let (ended, log) = drive_fallback_over(
                RuleIn::Now,
                Vec::new(),
                Ok(start),
                Vec::new(),
                Some(Vec::new()),
                vec![nm_not_running()],
                NETWORKD_STOP_GRACE * 20,
            )
            .await;
            drop(guard);
            assert_eq!(ended, None, "{case}: {log:?}");
            let said: Vec<String> = [tracing::Level::INFO, tracing::Level::WARN]
                .into_iter()
                .flat_map(|level| captured.messages_at(level))
                .collect();
            assert!(said.is_empty(), "{case}: {said:?}");
        }

        let (captured, guard) = hytte_config::test_support::capture();
        let (ended, log) = drive_fallback_over(
            RuleIn::Now,
            vec![sign(30, NM_STARTS)],
            Ok(idle()),
            Vec::new(),
            Some(vec![Ok(idle())]),
            vec![nm_not_running(), nm_not_running()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        drop(guard);
        assert_eq!(ended, None, "{log:?}");
        let infos = captured.messages_at(tracing::Level::INFO);
        assert_eq!(infos.len(), 3, "{infos:?}");
        assert!(infos[0].contains("NetworkManager has started"), "{infos:?}");
        assert!(infos[1].contains("manages none of its links"), "{infos:?}");
        assert!(infos[2].contains("not running after all"), "{infos:?}");
    }

    // --- a NetworkManager that starts beside a networkd that manages nothing (#1688) ---

    const NM_STARTS: (&str, &str, &str) = (NM_NAME, "", ":1.20");

    /// The links of a networkd that manages none of them.
    fn idle() -> Vec<NetworkdLink> {
        vec![unmanaged("lo"), unmanaged("eth0")]
    }

    /// The links of a networkd that manages one of them.
    fn managing() -> Vec<NetworkdLink> {
        vec![unmanaged("lo"), managed("eth0")]
    }

    /// The links of a networkd that has not decided about `eth0` yet.
    fn undecided() -> Vec<NetworkdLink> {
        vec![unmanaged("lo"), pending("eth0")]
    }

    /// networkd runs and manages none of its links, and `NetworkManager`
    /// takes its name at 30 s: the watch reads networkd at once, finds
    /// nothing managed, reads `NetworkManager`, and ends with that reading,
    /// handed over because networkd manages nothing. No grace period:
    /// networkd has not stopped. A networkd whose one configured link is
    /// configured only by systemd's own file manages nothing either.
    ///
    /// **Falsification:** ignore `NetworkManager` taking its name while
    /// networkd runs (`(Running, NmOwned) → Running`, the rule before this)
    /// and the watch does not end; hand over without reading networkd and
    /// the record has no networkd read.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_starts_beside_a_networkd_that_manages_nothing_takes_the_list() {
        for links in [
            Ok(idle()),
            Ok(vec![unmanaged("lo"), vendor_configured("ve-web")]),
        ] {
            let (ended, log) = drive_fallback_with_networkd(
                vec![sign(30, NM_STARTS)],
                Vec::new(),
                vec![links],
                vec![nm_links()],
                NETWORKD_STOP_GRACE * 20,
            )
            .await;
            assert_eq!(
                ended,
                Some((
                    Handover::ManagesNothing,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(30)
                )),
                "{log:?}"
            );
            assert_eq!(
                log,
                [
                    "subscribe",
                    "rule installed",
                    "first read of networkd @0s",
                    "org.freedesktop.NetworkManager owned",
                    "read networkd @30s",
                    "read nm @30s",
                ]
            );
        }
    }

    /// A networkd that manages a link when `NetworkManager` takes its name
    /// stays the source: `NetworkManager` is not read, and the watch waits
    /// again as before, so a stop later is replaced after its own grace
    /// period. A later `NetworkManager` start reads networkd again, and once
    /// networkd manages nothing, `NetworkManager` takes the list then.
    ///
    /// **Falsification:** hand over on `NetworkManager` starting whatever
    /// networkd manages, or read `Manages::Yes` as `No`, and the first case
    /// ends at 30 s; leave the watch anywhere but `Running` after it and the
    /// stop at 100 s is not replaced at 110 s.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_starts_beside_a_networkd_that_manages_a_link_changes_nothing() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(100, LOST)],
            Vec::new(),
            vec![Ok(managing())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(110)
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.NetworkManager owned",
                "read networkd @30s",
                "org.freedesktop.network1 lost",
                "read nm @110s",
            ]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(60, NM_STARTS)],
            Vec::new(),
            vec![Ok(managing()), Ok(idle())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(60)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read networkd @60s", "read nm @60s"]
        );
    }

    /// A networkd with a link it has not decided about (`pending`), or whose
    /// `Describe` failed, and none it manages, is not replaced on that
    /// reading: the watch reads networkd again [`NETWORKD_RECHECK`] later,
    /// and the decided reading then settles it. Nothing managed:
    /// `NetworkManager` takes the list at 40 s. A link managed: nothing
    /// changes, and `NetworkManager` is never read.
    ///
    /// **Falsification:** read `NotYet` as `No` and the first cases end at
    /// 30 s, and the last reads `NetworkManager`; as `Yes` (no re-read) and
    /// the first cases do not end.
    #[tokio::test(start_paused = true)]
    async fn an_undecided_networkd_beside_a_networkmanager_that_started_is_read_again() {
        for unsettled in [pending("eth0"), unread("eth0")] {
            let state = unsettled.administrative;
            let (ended, log) = drive_fallback_with_networkd(
                vec![sign(30, NM_STARTS)],
                Vec::new(),
                vec![Ok(vec![unmanaged("lo"), unsettled]), Ok(idle())],
                vec![nm_links()],
                NETWORKD_STOP_GRACE * 20,
            )
            .await;
            assert_eq!(
                ended,
                Some((
                    Handover::ManagesNothing,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(40)
                )),
                "{state:?}: {log:?}"
            );
            assert_eq!(
                log.iter()
                    .filter(|l| l.starts_with("read"))
                    .collect::<Vec<_>>(),
                ["read networkd @30s", "read networkd @40s", "read nm @40s"],
                "{state:?}"
            );
        }

        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS)],
            Vec::new(),
            vec![Ok(undecided()), Ok(managing())],
            Vec::new(),
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read networkd @40s"]
        );
    }

    /// A networkd that never decides gives way after the fast re-reads
    /// (#1718 review, LOW-2): three undecided re-reads 10 s apart, and the
    /// fourth undecided reading in a row, 30 s after the first, is read as
    /// none managed, so `NetworkManager` is read and takes the list. A read
    /// that fails is read again after 10 s and neither adds to the count
    /// nor ends it. A sign from the bus (here `NetworkManager` taking its
    /// name again) reads networkd at once and starts the count over.
    ///
    /// - Undecided for good: reads at 30, 40, 50 and 60 s, and
    ///   `NetworkManager` at 60 s.
    /// - Three undecided, a failed read, one more undecided: 30, 40, 50, 60
    ///   (fails) and 70 s, since the failed read left the count at three.
    /// - Two undecided, `NetworkManager` taking its name again at 45 s, then
    ///   undecided for good: 30, 40, 45, 55, 65 and 75 s.
    ///
    /// Each script holds exactly the reads it should take, so a read past
    /// them fails the test.
    ///
    /// **Falsification:** let the re-check run unbounded (no cap in
    /// `Fallback::after_checking`) and each case reads networkd past its
    /// script; reset the count on a failed read and the second does; keep
    /// the count across a sign and the third ends at 55 s.
    #[tokio::test(start_paused = true)]
    async fn an_undecided_networkd_gives_way_after_the_fast_re_reads() {
        let failed = || Err(anyhow::anyhow!("ListLinks: call timeout"));
        for (case, items, reads, want) in [
            (
                "undecided for good",
                vec![sign(30, NM_STARTS)],
                vec![
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                ],
                vec![30, 40, 50, 60],
            ),
            (
                "a failed read among them",
                vec![sign(30, NM_STARTS)],
                vec![
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                    failed(),
                    Ok(undecided()),
                ],
                vec![30, 40, 50, 60, 70],
            ),
            (
                "a sign among them",
                vec![sign(30, NM_STARTS), sign(45, NM_STARTS)],
                vec![
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                    Ok(undecided()),
                ],
                vec![30, 40, 45, 55, 65, 75],
            ),
        ] {
            let (ended, log) = drive_fallback_with_networkd(
                items,
                Vec::new(),
                reads,
                vec![nm_links()],
                NETWORKD_RECHECK_SLOW * 10,
            )
            .await;
            let last = *want.last().expect("a read");
            assert_eq!(
                ended,
                Some((
                    Handover::ManagesNothing,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(last)
                )),
                "{case}: {log:?}"
            );
            let mut reads: Vec<String> = want
                .iter()
                .map(|at| format!("read networkd @{at}s"))
                .collect();
            reads.push(format!("read nm @{last}s"));
            assert_eq!(
                log.iter()
                    .filter(|l| l.starts_with("read"))
                    .cloned()
                    .collect::<Vec<_>>(),
                reads,
                "{case}"
            );
        }
    }

    /// `NetworkManager` giving its name up while the watch checks networkd
    /// for it ends the check: there is nothing to hand the list to, so
    /// networkd stays the source and is not read again, and the watch is
    /// back to waiting (#1718 review, LOW-2). Until the review this was no
    /// sign, so an undecided networkd went on being read for a
    /// `NetworkManager` that was gone.
    ///
    /// - Gone at 35 s while an undecided networkd waits to be read again:
    ///   no read at 40 s, and networkd stopping at 100 s is replaced at
    ///   110 s, as from `Running`.
    /// - Gone at 32 s while `NetworkManager` is read beside an idle
    ///   networkd: the read is dropped and nothing ends.
    ///
    /// **Falsification:** read `NetworkManager` losing its name as no sign
    /// (or as any other sign during a check) and both cases read networkd
    /// past their scripts.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_gone_during_the_check_ends_it() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(35, NM_LOST), sign(100, LOST)],
            Vec::new(),
            vec![Ok(undecided())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(110)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read nm @110s"]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(32, NM_LOST)],
            Vec::new(),
            vec![Ok(idle())],
            vec![(Duration::from_secs(5), Ok(vec!["nm0".to_owned()]))],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read nm @30s"]
        );
    }

    /// networkd stopping while the watch checks it is a stop like any other:
    /// the grace period starts, `NetworkManager` is read at its end, and the
    /// handover is for a networkd that stopped. Whether the watch sees the
    /// loss (at 35 s, while it waits to read an undecided networkd again)
    /// or reads networkd and finds it gone (at 30 s).
    ///
    /// **Falsification:** read networkd not running as a failed read and
    /// the second case reads networkd again at 40 s rather than
    /// `NetworkManager`; let the loss restart the check instead and the
    /// first reads networkd at 35 s rather than waiting out the grace.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_that_stops_during_the_check_is_a_stop() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(35, LOST)],
            Vec::new(),
            vec![Ok(undecided())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(45)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read nm @45s"]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS)],
            Vec::new(),
            vec![not_running()],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(40)
            )),
            "{log:?}"
        );
    }

    /// A `NetworkManager` that is not running by the time it is read (it
    /// took its name and gave it up again) leaves networkd the source: the
    /// watch waits for a sign, with no timer, and `NetworkManager` taking its
    /// name again starts a new check.
    ///
    /// **Falsification:** read it as a `NetworkManager` that failed to
    /// answer and networkd is read again at 40 s; leave the watch at
    /// `NmAbsent` and the second start reads `NetworkManager` without
    /// reading networkd first.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_gone_again_before_it_is_read_leaves_networkd_the_source() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(100, NM_STARTS)],
            Vec::new(),
            vec![Ok(idle()), Ok(idle())],
            vec![nm_not_running(), nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(100)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            [
                "read networkd @30s",
                "read nm @30s",
                "read networkd @100s",
                "read nm @100s"
            ]
        );
    }

    /// A `NetworkManager` that is running and fails to answer beside a
    /// networkd that manages nothing is read again 10 s later, networkd
    /// first, and said once at `warn!`; its answer then takes the list and
    /// is said once at `info!`.
    ///
    /// **Falsification:** wait for a sign after the failure (as for "not
    /// running") and the watch does not end; read `NetworkManager` again
    /// without networkd first and the second networkd read is missing.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_fails_beside_an_idle_networkd_is_read_again() {
        let failed = || (Duration::ZERO, Err(timed_out()));
        let (captured, _guard) = hytte_config::test_support::capture();
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS)],
            Vec::new(),
            vec![Ok(idle()), Ok(idle()), Ok(idle())],
            vec![failed(), failed(), nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(50)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            [
                "read networkd @30s",
                "read nm @30s",
                "read networkd @40s",
                "read nm @40s",
                "read networkd @50s",
                "read nm @50s",
            ]
        );
        let warnings = captured.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("failed to answer"), "{warnings:?}");
        let infos = captured.messages_at(tracing::Level::INFO);
        assert_eq!(
            infos
                .iter()
                .filter(|m| m.contains("NetworkManager answers again"))
                .count(),
            1,
            "{infos:?}"
        );
    }

    /// A `NetworkManager` that fails to answer beside a networkd that stays
    /// undecided is read again 10 s later too, networkd first: networkd is
    /// read at 30, 40, 50 and 60 s, `NetworkManager` at 60 s (it fails),
    /// networkd again at 70 s, still undecided, and `NetworkManager` at 70 s,
    /// which answers. Until the #1718 re-review the re-read after the failure
    /// started networkd's undecided count over, so `NetworkManager` was read
    /// again only at 100 s, after three more re-reads (the re-review's
    /// scratch test S2, made permanent).
    ///
    /// **Falsification:** start the count over after the failure
    /// (`undecided: 0` in `Fallback::after_failed_read`) and the watch
    /// reads networkd at 80, 90 and 100 s and ends at 100 s.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_fails_beside_an_undecided_networkd_is_read_again_10_s_later() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS)],
            Vec::new(),
            std::iter::repeat_with(|| Ok(undecided()))
                .take(12)
                .collect(),
            vec![(Duration::ZERO, Err(timed_out())), nm_links()],
            NETWORKD_STOP_GRACE * 30,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(70)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            [
                "read networkd @30s",
                "read networkd @40s",
                "read networkd @50s",
                "read networkd @60s",
                "read nm @60s",
                "read networkd @70s",
                "read nm @70s",
            ]
        );
    }

    /// The two reads of `NetworkManager` say a `NetworkManager` that fails
    /// to answer once each, on latches of their own (#1718 review): one that
    /// failed beside an idle networkd (30 s) and fails again after that
    /// networkd stopped (35 s, read at 45 s) is said twice, once for each,
    /// and its answer (55 s) once.
    ///
    /// **Falsification:** share one latch between the two reads (the rule
    /// before the review) and one warning is recorded.
    #[tokio::test(start_paused = true)]
    async fn each_networkmanager_read_says_its_own_failure() {
        let failed = || (Duration::ZERO, Err(timed_out()));
        let (captured, _guard) = hytte_config::test_support::capture();
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(35, LOST)],
            Vec::new(),
            vec![Ok(idle())],
            vec![failed(), failed(), nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(55)
            )),
            "{log:?}"
        );
        let warnings = captured.warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("manages none of its links"),
            "{warnings:?}"
        );
        assert!(warnings[1].contains("has stopped"), "{warnings:?}");
        let infos = captured.messages_at(tracing::Level::INFO);
        assert_eq!(
            infos
                .iter()
                .filter(|m| m.contains("NetworkManager answers again"))
                .count(),
            1,
            "{infos:?}"
        );
    }

    /// A sign while `NetworkManager` is being read beside an idle networkd
    /// drops the read and checks networkd again: networkd changing hands at
    /// 32 s, mid-read, is a networkd that may now manage a link, and here it
    /// does. A hole (35 s) while networkd is read again later is handled the
    /// same way, by reading networkd, not by asking for its owner.
    ///
    /// **Falsification:** await the `NetworkManager` read without the
    /// subscription beside it and the first case ends at 35 s with
    /// `NetworkManager`'s reading; send a hole in the check to `Ask` and
    /// the second case asks for networkd's owner at 35 s.
    #[tokio::test(start_paused = true)]
    async fn a_sign_during_the_check_reads_networkd_again() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![
                sign(30, NM_STARTS),
                sign(32, (NETWORKD_NAME, ":1.4", ":1.9")),
            ],
            Vec::new(),
            vec![Ok(idle()), Ok(managing())],
            vec![(Duration::from_secs(5), Ok(vec!["nm0".to_owned()]))],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read nm @30s", "read networkd @32s"]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), (35, SignalItem::Resubscribed)],
            Vec::new(),
            vec![Ok(undecided()), Ok(idle())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(35)
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.NetworkManager owned",
                "read networkd @30s",
                "marker",
                "read networkd @35s",
                "read nm @35s",
            ]
        );
    }

    /// A `NetworkManager` that takes its name while networkd is in its
    /// restart gap (lost at 30 s, `NetworkManager` at 31 s, back at 32 s),
    /// and a networkd that comes back managing nothing: networkd is read
    /// once it is back, and `NetworkManager` takes the list then. Before the
    /// #1718 review (LOW-1) the start fell into the grace period, which
    /// passed it over, and networkd's return went straight back to
    /// `Running`, so the list stayed on a networkd that manages nothing. One
    /// that comes back managing a link is kept, and `NetworkManager` is not
    /// read.
    ///
    /// **Falsification:** send `(Stopped, NetworkdOwned)` back to `Running`
    /// and the first case does not end.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_that_starts_inside_a_networkd_restart_is_not_forgotten() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, LOST), sign(31, NM_STARTS), sign(32, BACK)],
            Vec::new(),
            vec![Ok(idle())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(32)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @32s", "read nm @32s"]
        );

        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, LOST), sign(31, NM_STARTS), sign(32, BACK)],
            Vec::new(),
            vec![Ok(managing())],
            Vec::new(),
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @32s"]
        );
    }

    /// networkd restarting in the middle of a check (`NetworkManager` at
    /// 30 s, an undecided reading, networkd lost at 35 s and back at 36 s)
    /// does not end the check: networkd is read again once it is back, and a
    /// networkd that manages nothing then hands the list over (#1718 review,
    /// LOW-1).
    ///
    /// **Falsification:** send `(Stopped, NetworkdOwned)` back to `Running`
    /// and the watch does not end.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_that_restarts_during_the_check_is_checked_again() {
        let (ended, log) = drive_fallback_with_networkd(
            vec![sign(30, NM_STARTS), sign(35, LOST), sign(36, BACK)],
            Vec::new(),
            vec![Ok(undecided()), Ok(idle())],
            vec![nm_links()],
            NETWORKD_STOP_GRACE * 20,
        )
        .await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(36)
            )),
            "{log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("read"))
                .collect::<Vec<_>>(),
            ["read networkd @30s", "read networkd @36s", "read nm @36s"]
        );
    }

    /// Where a failed read of `NetworkManager` moves the stop watch, as a
    /// table: from a networkd that stopped (`ReadNm`), not running waits for
    /// a sign and any other failure reads it again on a timer; beside a
    /// networkd that runs and manages nothing (`ReadNmForIdle`, #1688), not
    /// running leaves networkd the source and any other failure reads both
    /// again on a timer, networkd first, as the last of its fast re-reads
    /// (#1718 re-review).
    ///
    /// **Falsification:** each arm of `Fallback::after_failed_read` changed
    /// fails its row here.
    #[test]
    fn where_a_failed_networkmanager_read_leads() {
        let now = tokio::time::Instant::now();
        let failed = Fallback::NmFailed {
            until: now + NETWORKD_RECHECK,
        };
        let idle_failed = Fallback::RecheckNetworkd {
            until: now + NETWORKD_RECHECK,
            undecided: NETWORKD_RECHECK_FAST_TRIES,
        };
        for (from, error, to) in [
            (
                Fallback::ReadNm,
                refused("org.freedesktop.DBus.Error.NameHasNoOwner"),
                Fallback::NmAbsent,
            ),
            (
                Fallback::ReadNm,
                refused("org.freedesktop.DBus.Error.ServiceUnknown"),
                Fallback::NmAbsent,
            ),
            (Fallback::ReadNm, timed_out(), failed),
            (
                Fallback::ReadNm,
                refused("org.freedesktop.DBus.Error.AccessDenied"),
                failed,
            ),
            // Beside a networkd that runs and manages nothing (#1688):
            // `NetworkManager` not running leaves networkd the source, and
            // one that failed to answer is read again networkd first.
            (
                Fallback::ReadNmForIdle,
                refused("org.freedesktop.DBus.Error.NameHasNoOwner"),
                Fallback::Running,
            ),
            (
                Fallback::ReadNmForIdle,
                refused("org.freedesktop.DBus.Error.ServiceUnknown"),
                Fallback::Running,
            ),
            (Fallback::ReadNmForIdle, timed_out(), idle_failed),
            (
                Fallback::ReadNmForIdle,
                refused("org.freedesktop.DBus.Error.AccessDenied"),
                idle_failed,
            ),
        ] {
            assert_eq!(from.after_failed_read(&error, now), to, "{from:?}, {error}");
        }
    }

    /// The stop watch's steps, as a table: what each sign and answer moves
    /// each step to. Since #1688's last residual that includes
    /// `NetworkManager` taking its name while networkd runs, which starts a
    /// check of networkd where it used to change nothing, and the three
    /// steps of that check. Since the #1718 review networkd taking its name
    /// back after a stop starts that check too, where it used to go straight
    /// back to `Running`, and since its re-review a hole anywhere starts it,
    /// where a hole while networkd was away asked for networkd's owner.
    ///
    /// `NmLost` has rows only for the three steps of a check and, since
    /// #1724, `Running`: `next_sign` passes it over everywhere else, so
    /// `on_sign` never sees it there. The re-review removed the five
    /// identity rows that pinned that dead arm; the filter is pinned by
    /// `networkmanager_gone_while_it_is_read_after_a_stop_does_not_resend_the_read`.
    /// In `Running` it changes no step: it ends the wait, so the idle
    /// re-read's timer goes with `NetworkManager`
    /// (`without_networkmanager_the_stop_watch_reads_networkd_on_no_timer`).
    ///
    /// **Falsification:** each arm of `Fallback::on_sign` and
    /// `Fallback::after_asking` changed fails its row here; restore the old
    /// `(Running, NmOwned) → Running` and its row does, and the old
    /// `(Stopped, NetworkdOwned) → Running` and its row does, and the old
    /// `(Running, Hole) → Ask` and its row does, and the old hole → `Ask`
    /// anywhere else and the five rows of a hole after a stop or in `Unsure`
    /// do.
    #[test]
    fn the_fallback_rule() {
        use OwnerSign::{Hole, NetworkdLost, NetworkdOwned, NmLost, NmOwned};

        let now = tokio::time::Instant::now();
        let grace = NETWORKD_STOP_GRACE;
        let stopped = Fallback::Stopped { until: now + grace };
        let failed = Fallback::NmFailed {
            until: now + NETWORKD_RECHECK,
        };
        let later = now + Duration::from_secs(3);

        assert_eq!(
            Fallback::after_asking(&Ok(true), now, grace),
            Fallback::Running
        );
        assert_eq!(Fallback::after_asking(&Ok(false), now, grace), stopped);
        assert_eq!(
            Fallback::after_asking(&Err(timed_out()), now, grace),
            Fallback::Unsure
        );

        let check = Fallback::CheckNetworkd { undecided: 0 };
        let rechecking = Fallback::RecheckNetworkd {
            until: now + NETWORKD_RECHECK,
            undecided: 2,
        };
        for (from, sign, to) in [
            (
                Fallback::Running,
                NetworkdLost,
                Fallback::Stopped {
                    until: later + grace,
                },
            ),
            (Fallback::Running, NetworkdOwned, Fallback::Running),
            (Fallback::Running, NmOwned, check),
            (Fallback::Running, NmLost, Fallback::Running),
            (Fallback::Running, Hole, check),
            (Fallback::Unsure, NmOwned, check),
            (
                check,
                NetworkdLost,
                Fallback::Stopped {
                    until: later + grace,
                },
            ),
            (check, NetworkdOwned, check),
            (check, NmOwned, check),
            (check, Hole, check),
            (Fallback::CheckNetworkd { undecided: 4 }, NmOwned, check),
            (
                rechecking,
                NetworkdLost,
                Fallback::Stopped {
                    until: later + grace,
                },
            ),
            (rechecking, NetworkdOwned, check),
            (rechecking, NmOwned, check),
            (rechecking, Hole, check),
            (
                Fallback::ReadNmForIdle,
                NetworkdLost,
                Fallback::Stopped {
                    until: later + grace,
                },
            ),
            (Fallback::ReadNmForIdle, NetworkdOwned, check),
            (Fallback::ReadNmForIdle, NmOwned, check),
            (check, NmLost, Fallback::Running),
            (rechecking, NmLost, Fallback::Running),
            (Fallback::ReadNmForIdle, NmLost, Fallback::Running),
            (Fallback::ReadNmForIdle, Hole, check),
            (stopped, NetworkdOwned, check),
            (stopped, NetworkdLost, stopped),
            (stopped, NmOwned, stopped),
            (stopped, Hole, check),
            (Fallback::ReadNm, NetworkdOwned, check),
            (Fallback::ReadNm, NmOwned, Fallback::ReadNm),
            (Fallback::ReadNm, NetworkdLost, Fallback::ReadNm),
            (Fallback::ReadNm, Hole, check),
            (Fallback::NmAbsent, NmOwned, Fallback::ReadNm),
            (Fallback::NmAbsent, NetworkdOwned, check),
            (Fallback::NmAbsent, NetworkdLost, Fallback::NmAbsent),
            (Fallback::NmAbsent, Hole, check),
            (failed, NmOwned, Fallback::ReadNm),
            (failed, NetworkdOwned, check),
            (failed, NetworkdLost, failed),
            (failed, Hole, check),
            (Fallback::Unsure, Hole, check),
            (Fallback::Unsure, NetworkdOwned, Fallback::Ask),
            (Fallback::Unsure, NetworkdLost, Fallback::Ask),
        ] {
            assert_eq!(from.on_sign(sign, later, grace), to, "{from:?} + {sign:?}");
        }
    }

    /// Where the bus's answer about `NetworkManager`'s name, asked on a
    /// verdict from `listen`'s poll that networkd manages nothing, leaves the
    /// stop watch, as a table (#1726): no owner leaves networkd the source,
    /// unread; an owner, or an answer the bus could not give, checks it.
    ///
    /// **Falsification:** each arm of `Fallback::after_the_verdict` changed
    /// fails its row here.
    #[test]
    fn where_the_polls_verdict_leads() {
        let check = Fallback::CheckNetworkd { undecided: 0 };
        for (answer, to) in [
            (Ok(false), Fallback::Running),
            (Ok(true), check),
            (Err(timed_out()), check),
        ] {
            assert_eq!(Fallback::after_the_verdict(&answer), to, "{answer:?}");
        }
    }

    /// `refresh` sends its verdict only when it changes (#1726): a poll whose
    /// reading holds still wakes nothing, whatever the reading says, and each
    /// change wakes the receiver once, with the latest verdict, a change
    /// between `No` and `NotYet` included (the orchestrator's decision on
    /// #1727).
    ///
    /// **Falsification:** send every verdict (`send_replace` in
    /// `send_verdict`) and the unchanged sends mark the receiver changed;
    /// send only when the verdict leaves `Yes` or comes back to it (the rule
    /// at `1c4c1bdc`) and the `No`-to-`NotYet` and `NotYet`-to-`No` rows do
    /// not.
    #[test]
    fn the_poll_sends_its_verdict_only_when_it_changes() {
        let (verdict_out, mut verdict) = tokio::sync::watch::channel(Manages::Yes);
        for (manages, changed) in [
            (Manages::Yes, false),
            (Manages::No, true),
            (Manages::No, false),
            (Manages::NotYet, true),
            (Manages::NotYet, false),
            (Manages::Yes, true),
            (Manages::NotYet, true),
            (Manages::No, true),
            (Manages::Yes, true),
        ] {
            send_verdict(&verdict_out, manages);
            assert_eq!(
                verdict.has_changed().expect("the sender is here"),
                changed,
                "{manages:?}"
            );
            assert_eq!(*verdict.borrow_and_update(), manages);
        }
    }

    /// The stop watch's wait for a verdict (`stops_managing`, #1726) ends on
    /// a change it has not seen to anything but `Yes`, once: a verdict it has
    /// seen does not end it again; a change from `No` to `NotYet`, or back,
    /// does (the orchestrator's decision on #1727); a `Yes` does not; a
    /// change sent while nothing waited ends the next wait, even after a
    /// return to `Yes` nothing saw; a change that a `Yes` follows before
    /// anything looks is not seen; and a sender that is gone ends nothing.
    ///
    /// **Falsification:** wait on the current verdict rather than a change
    /// (level, not edge) and the second wait ends at once; end the wait on
    /// `No` alone and the change to `NotYet` does not; send only when the
    /// verdict leaves `Yes` or comes back to it (the rule at `1c4c1bdc`) and
    /// the `NotYet` after the seen `No` does not; read a closed channel as a
    /// change and the last does.
    #[tokio::test(start_paused = true)]
    async fn the_stop_watch_waits_for_a_verdict_other_than_yes_it_has_not_seen() {
        use futures_util::FutureExt;

        let (verdict_out, mut verdict) = tokio::sync::watch::channel(Manages::Yes);
        assert!(stops_managing(&mut verdict).now_or_never().is_none());

        send_verdict(&verdict_out, Manages::No);
        assert!(stops_managing(&mut verdict).now_or_never().is_some());
        assert!(
            stops_managing(&mut verdict).now_or_never().is_none(),
            "a verdict the watch has seen moved it again"
        );
        send_verdict(&verdict_out, Manages::NotYet);
        assert!(
            stops_managing(&mut verdict).now_or_never().is_some(),
            "a change from No to NotYet did not move the watch"
        );
        send_verdict(&verdict_out, Manages::No);
        assert!(
            stops_managing(&mut verdict).now_or_never().is_some(),
            "a change from NotYet to No did not move the watch"
        );

        send_verdict(&verdict_out, Manages::Yes);
        assert!(stops_managing(&mut verdict).now_or_never().is_none());
        send_verdict(&verdict_out, Manages::NotYet);
        assert!(
            stops_managing(&mut verdict).now_or_never().is_some(),
            "a change to an undecided verdict did not move the watch"
        );

        send_verdict(&verdict_out, Manages::Yes);
        send_verdict(&verdict_out, Manages::No);
        assert!(
            stops_managing(&mut verdict).now_or_never().is_some(),
            "a change after a return to Yes nothing saw was lost"
        );

        send_verdict(&verdict_out, Manages::Yes);
        send_verdict(&verdict_out, Manages::No);
        send_verdict(&verdict_out, Manages::Yes);
        assert!(
            stops_managing(&mut verdict).now_or_never().is_none(),
            "a verdict the poll had already taken back to Yes moved the watch"
        );

        send_verdict(&verdict_out, Manages::No);
        drop(verdict_out);
        assert!(
            stops_managing(&mut verdict).now_or_never().is_some(),
            "a change sent before the sender went was lost"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(60), stops_managing(&mut verdict))
                .await
                .is_err(),
            "a closed channel moved the watch"
        );
    }

    /// What a read of networkd's links, made because `NetworkManager` took
    /// its name, moves the stop watch to, as a table (#1688): a link
    /// networkd manages keeps it; none, and none undecided, reads
    /// `NetworkManager`; an undecided one reads networkd again on the
    /// takeover watch's back-off, counting one more, and after
    /// three re-reads in a row is read as none managed (#1718 review, LOW-2); networkd not running
    /// starts the grace period; another failure reads it again after the
    /// first interval, the count unchanged.
    ///
    /// **Falsification:** each arm of `Fallback::after_checking` changed
    /// fails its row here: read `NotYet` as `No` and the undecided rows read
    /// `ReadNmForIdle`; let the undecided re-check run unbounded and the
    /// fourth and fifth undecided rows read `RecheckNetworkd`; reset the count on a failed read and the last row does.
    #[test]
    fn the_check_of_a_networkd_beside_a_networkmanager_that_started() {
        let now = tokio::time::Instant::now();
        let grace = NETWORKD_STOP_GRACE;
        let read = |links: Vec<NetworkdLink>| -> Result<Vec<NetworkdLink>> { Ok(links) };
        let recheck = |after: Duration, undecided| Fallback::RecheckNetworkd {
            until: now + after,
            undecided,
        };
        for (reading, undecided, to, case) in [
            (
                read(vec![unmanaged("lo"), managed("eth0")]),
                0,
                Fallback::Running,
                "a link networkd manages",
            ),
            (
                read(vec![unmanaged("lo"), vendor_configured("ve-web")]),
                0,
                Fallback::ReadNmForIdle,
                "only systemd's own file",
            ),
            (
                read(vec![unmanaged("lo"), unmanaged("eth0")]),
                5,
                Fallback::ReadNmForIdle,
                "nothing managed",
            ),
            (
                read(vec![unmanaged("lo"), pending("eth0")]),
                0,
                recheck(NETWORKD_RECHECK, 1),
                "a pending link, first",
            ),
            (
                read(vec![unmanaged("lo"), unread("eth0")]),
                2,
                recheck(NETWORKD_RECHECK, 3),
                "an unread link, third",
            ),
            (
                read(vec![unmanaged("lo"), pending("eth0")]),
                3,
                Fallback::ReadNmForIdle,
                "a pending link, fourth",
            ),
            (
                read(vec![unmanaged("lo"), unread("eth0")]),
                7,
                Fallback::ReadNmForIdle,
                "an unread link, eighth",
            ),
            (
                not_running(),
                3,
                Fallback::Stopped { until: now + grace },
                "networkd not running",
            ),
            (
                Err(anyhow::anyhow!("ListLinks: call timeout")),
                3,
                recheck(NETWORKD_RECHECK, 3),
                "a failed read",
            ),
        ] {
            assert_eq!(
                Fallback::after_checking(&reading, undecided, now, grace),
                to,
                "{case}"
            );
        }
    }

    /// A [`LinkSink`] that records the link names and the source every write
    /// leaves the three handles at (#1718 review, LOW-4).
    struct Recorder {
        links: std::cell::RefCell<Vec<String>>,
        source: std::cell::Cell<LinkSource>,
        seen: std::cell::RefCell<Vec<(Vec<String>, LinkSource)>>,
    }

    impl Recorder {
        /// A recorder whose handles hold `links` from `source`.
        fn at(links: &[&str], source: LinkSource) -> Self {
            Self {
                links: std::cell::RefCell::new(links.iter().map(|&l| l.to_owned()).collect()),
                source: std::cell::Cell::new(source),
                seen: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn record(&self) {
            self.seen
                .borrow_mut()
                .push((self.links.borrow().clone(), self.source.get()));
        }
    }

    impl LinkSink for Recorder {
        fn links(&self, links: Vec<Link>) {
            *self.links.borrow_mut() = links.into_iter().map(|l| l.name).collect();
            self.record();
        }

        fn primary(&self, _: Option<Link>) {
            self.record();
        }

        fn source(&self, source: LinkSource) {
            self.source.set(source);
            self.record();
        }
    }

    /// The switch to `NetworkManager` ([`fall_back`]), write by write: the
    /// label is retracted to `Unknown` first, then `NetworkManager`'s list,
    /// its primary link and its label are written. So no state the writes
    /// pass through has networkd's list under `NetworkManager`'s name or
    /// `NetworkManager`'s under networkd's (#1718 review, LOW-4).
    ///
    /// **Falsification:** write `NetworkManager`'s label before its links
    /// (`LinkSource::NetworkManager` in place of the retraction, or the label
    /// first in `networkd_nm::publish_to`) and the first state is networkd's
    /// list labelled `NetworkManager`; drop the retraction and the second is
    /// `NetworkManager`'s list labelled `Networkd`. The review measured both
    /// mutations leaving `real_bus` green: its recorder runs on another task
    /// and sees a state between two synchronous writes only by luck.
    #[test]
    fn the_switch_to_networkmanager_never_mislabels_a_list() {
        for handover in [Handover::Stopped, Handover::ManagesNothing] {
            let out = Recorder::at(&["eth0"], LinkSource::Networkd);
            fall_back(handover, vec![link("nm0")], &out);
            let nm0 = || vec!["nm0".to_owned()];
            assert_eq!(
                out.seen.into_inner(),
                [
                    (vec!["eth0".to_owned()], LinkSource::Unknown),
                    (nm0(), LinkSource::Unknown),
                    (nm0(), LinkSource::Unknown),
                    (nm0(), LinkSource::NetworkManager),
                ],
                "{handover:?}"
            );
        }
    }

    /// networkd's publication ([`publish_to`]), write by write: the list,
    /// the primary link, then the label, the order every refresh has written
    /// them in. So the switch to networkd ([`take_over`]) shows networkd's
    /// list under the old label for the length of those writes, as `n8` in
    /// `real_bus` says, and the switch the other way retracts the label
    /// first ([`fall_back`]).
    ///
    /// **Falsification:** write the label first and the first state is
    /// `(["eth0"], Networkd)`.
    #[test]
    fn networkds_publication_writes_its_label_last() {
        let out = Recorder::at(&["nm0"], LinkSource::NetworkManager);
        publish_to(vec![managed("eth0")], &out);
        let eth0 = || vec!["eth0".to_owned()];
        assert_eq!(
            out.seen.into_inner(),
            [
                (eth0(), LinkSource::NetworkManager),
                (eth0(), LinkSource::NetworkManager),
                (eth0(), LinkSource::Networkd),
            ]
        );
    }

    /// Which `NameOwnerChanged` bodies are signs, and of what: networkd or
    /// `NetworkManager` gaining or losing its name, and nothing else. Since
    /// the #1718 review `NetworkManager` losing its name is one: the takeover
    /// watch follows it.
    ///
    /// **Falsification:** drop `NetworkManager` losing its name (the rule
    /// before the review) and its row fails; match the name by prefix and the
    /// look-alike does.
    #[test]
    fn which_owner_changes_are_signs() {
        for ((name, old, new), want) in [
            (LOST, Some(OwnerSign::NetworkdLost)),
            (BACK, Some(OwnerSign::NetworkdOwned)),
            (
                (NETWORKD_NAME, ":1.4", ":1.9"),
                Some(OwnerSign::NetworkdOwned),
            ),
            ((NM_NAME, "", ":1.20"), Some(OwnerSign::NmOwned)),
            ((NM_NAME, ":1.20", ""), Some(OwnerSign::NmLost)),
            (("org.freedesktop.network1.Extra", "", ":1.5"), None),
            (("org.bluez", "", ":1.3"), None),
        ] {
            let SignalItem::Event(evt) = noc_item(name, old, new) else {
                unreachable!("noc_item builds an event");
            };
            assert_eq!(owner_sign(&evt.body), want, "{name} {old:?} → {new:?}");
        }
    }

    // --- a networkd that starts managing a link while it runs (#1722) ---

    /// From `NetworkManager`, a networkd that answers managing none of its
    /// links is read again every [`NETWORKD_IDLE_RECHECK`], with nothing
    /// from the bus to wake the watch: a networkd that runs can start
    /// managing a link without changing hands (a `.network` file added,
    /// then `networkctl reload`). A re-read that finds it still idle waits
    /// another minute, and the first that finds a link it manages takes the
    /// list (#1722). Until #1722 the watch waited for the bus alone, and the
    /// list stayed on `NetworkManager` until networkd next restarted.
    ///
    /// **Falsification:** wait for the bus alone after an idle reading (no
    /// timer on `NextRead::Idle`, the watch before #1722) and the watch
    /// never ends; time it with the fast re-check instead and it ends at
    /// 20 s.
    #[tokio::test(start_paused = true)]
    async fn an_idle_networkd_beside_networkmanager_is_read_again_every_minute() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover(
            LinkBackend::NetworkManager,
            Vec::new(),
            vec![Ok(idle()), Ok(idle()), Ok(managing())],
            NETWORKD_IDLE_RECHECK * 10,
        )
        .await;
        assert_eq!(taken, Some(names(&managing())), "{log:?}");
        // With the rule in, a re-read asks nothing first: a loss of
        // `NetworkManager`'s name is a sign, or falls into a hole, which asks
        // (#1725 review, LOW 3).
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed",
                "read",
                "nm has owner",
                "read",
                "read"
            ]
        );
        assert_eq!(started.elapsed(), NETWORKD_IDLE_RECHECK * 2);
    }

    /// A re-read of an idle networkd that finds a link undecided, or that
    /// fails, does not switch: only a decided reading in which networkd
    /// manages a link does (#1722). Each goes on on its own schedule, which
    /// is the one it has whatever came before: an undecided reading or a
    /// failed read is read again [`NETWORKD_RECHECK`] later, and an idle
    /// one a minute later.
    ///
    /// - idle at 0 s, undecided at 60 s, managing at 70 s: taken at 70 s;
    /// - idle at 0 s, a failed read at 60 s, managing at 70 s: taken at 70 s;
    /// - idle at 0 s, undecided at 60 s, idle at 70 s, managing at 130 s:
    ///   back on the minute once the link is decided.
    ///
    /// **Falsification:** take over from `NetworkManager` on an undecided
    /// reading and the first and third cases end at 60 s; leave the
    /// undecided count running across an idle reading and nothing here
    /// changes, which `an_idle_reading_woken_by_its_own_timer_ends_the_undecided_count`
    /// pins.
    #[tokio::test(start_paused = true)]
    async fn an_idle_networkd_re_read_that_is_undecided_or_fails_does_not_switch() {
        let failed = || Err(anyhow::anyhow!("ListLinks: call timeout"));
        for (case, reads, ends_at) in [
            (
                "undecided",
                vec![Ok(idle()), Ok(undecided()), Ok(managing())],
                70,
            ),
            ("failed", vec![Ok(idle()), failed(), Ok(managing())], 70),
            (
                "undecided, then idle",
                vec![Ok(idle()), Ok(undecided()), Ok(idle()), Ok(managing())],
                130,
            ),
        ] {
            let read = reads.len();
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover(
                LinkBackend::NetworkManager,
                Vec::new(),
                reads,
                NETWORKD_IDLE_RECHECK * 10,
            )
            .await;
            assert_eq!(taken, Some(names(&managing())), "{case}: {log:?}");
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(ends_at),
                "{case}: {log:?}"
            );
            assert_eq!(
                log.iter().filter(|l| *l == "read").count(),
                read,
                "{case}: {log:?}"
            );
        }
    }

    /// The idle re-read runs only while `NetworkManager` is the source and
    /// networkd answers managing nothing (#1722):
    ///
    /// - a networkd a read found not running is waited for on the bus, for
    ///   as long as that takes: nothing is read for ten minutes, and it is
    ///   read when it takes its name;
    /// - a networkd that loses its name while the re-read is pending
    ///   cancels it: nothing is read at 60 s, and it is read when it takes
    ///   its name back, at 300 s;
    /// - a hole reads networkd at once, and the re-read is a minute from
    ///   that read, not from the one before it, so the hole's read is not
    ///   followed by a second one at 60 s;
    /// - `NetworkManager` restarting within its grace period leaves the
    ///   re-read where it was, at 60 s, where an idle networkd is kept (the
    ///   `NetworkManager` rule) and a managing one, at 120 s, is taken;
    /// - from no source an idle reading is taken at once, so there is
    ///   nothing to read again.
    ///
    /// A hole asks whether `NetworkManager` has its name before it reads
    /// (#1725 review, LOW 3); with the rule in and the last question
    /// answered, neither a re-read on the timer nor a read networkd changing
    /// hands prompts does.
    ///
    /// **Falsification:** arm the timer after a reading that found networkd
    /// not running too and the first case reads at 60 s; leave it armed
    /// when networkd loses its name and the second reads at 60 s; keep the
    /// timer of the reading before the hole and the third reads at 60 s.
    #[tokio::test(start_paused = true)]
    async fn the_idle_re_read_runs_only_beside_networkmanager_with_networkd_answering() {
        for (case, items, reads, ends_at, log_want) in [
            (
                "networkd not running",
                vec![sign(600, BACK)],
                vec![not_running(), Ok(managing())],
                600,
                vec!["org.freedesktop.network1 owned"],
            ),
            (
                "networkd lost while idle",
                vec![sign(30, LOST), sign(300, BACK)],
                vec![Ok(idle()), Ok(managing())],
                300,
                vec![
                    "org.freedesktop.network1 lost",
                    "org.freedesktop.network1 owned",
                ],
            ),
            (
                "a hole while idle",
                vec![(30, SignalItem::Resubscribed)],
                vec![Ok(idle()), Ok(idle()), Ok(managing())],
                90,
                vec!["marker", "nm has owner", "read"],
            ),
            (
                "NetworkManager restarted while idle",
                vec![sign(30, NM_LOST), sign(32, NM_STARTS)],
                vec![Ok(idle()), Ok(idle()), Ok(managing())],
                120,
                vec![
                    "org.freedesktop.NetworkManager lost",
                    "org.freedesktop.NetworkManager owned",
                    "read",
                ],
            ),
        ] {
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover_over(
                LinkBackend::NetworkManager,
                at_seconds(items),
                reads,
                NETWORKD_IDLE_RECHECK * 20,
            )
            .await;
            assert_eq!(taken, Some(names(&managing())), "{case}: {log:?}");
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(ends_at),
                "{case}: {log:?}"
            );
            let mut want = vec!["subscribe", "rule installed", "read", "nm has owner"];
            want.extend(log_want);
            want.push("read");
            assert_eq!(log, want, "{case}");
        }

        let (taken, log) = drive_takeover(
            LinkBackend::None,
            Vec::new(),
            vec![Ok(idle())],
            NETWORKD_IDLE_RECHECK * 20,
        )
        .await;
        assert_eq!(taken, Some(names(&idle())), "from no source: {log:?}");
        assert_eq!(log, ["subscribe", "rule installed", "read"]);
    }

    // --- a NetworkManager that gives its name up inside a hole (#1724) ---

    /// From `NetworkManager`, a `NetworkManager` that gave its name up inside
    /// a hole in the subscription (a marker, and the bus answering that it
    /// has no owner) is asked about at the hole, before networkd is read
    /// (#1725 review, LOW 3). That starts the grace period, as the question
    /// when the watch starts does (#1718 re-review): the hole's own reading
    /// is still judged by the `NetworkManager` rule, and networkd is read
    /// again at the end of the grace period, by the rule from no source, and
    /// takes the list.
    ///
    /// - Beside an idle networkd, a hole at 30 s: taken at 40 s. Until the
    ///   review the question waited for the idle re-read, and the list moved
    ///   at 100 s (the review's T1c).
    /// - Beside a networkd that stays undecided, a hole at 35 s (between two
    ///   of its re-reads): taken at 45 s. Until the review there was no idle
    ///   re-read beside it to ask, and the list never moved (T1).
    /// - A `NetworkManager` that holds its name keeps the list. The idle
    ///   re-reads at 90 s and 150 s then ask nothing: with the rule in, a
    ///   loss reaches the watch as a sign or falls into a hole, which asks.
    /// - One the bus could not say about keeps the list too, and the idle
    ///   re-read at 90 s asks again, since the unanswered question said
    ///   nothing (#1710; it finds it gone in
    ///   `an_unanswered_question_is_asked_again_at_the_next_read_on_a_timer`).
    ///   That question is answered, so the re-read at 150 s asks nothing
    ///   (the #1738 review, LOW-4).
    /// - One back within the grace period the question started (35 s) is a
    ///   restart, as for a loss the watch sees: nothing is read at its end.
    ///
    /// The rule landing late, and a bus that refuses it, are
    /// `without_the_rule_the_takeover_watch_asks_when_it_lands_or_on_a_timer`.
    ///
    /// **Falsification:** ask only on the idle timer (the watch before the
    /// review) and the first two cases do not end; ask on the idle timer
    /// with the rule in whatever the last answer was and the third case's
    /// record gains a question at 90 s; forget an unanswered question (the
    /// watch before #1710) and the fourth case's record loses its own; never
    /// forget one once a later one is answered and it gains one at 150 s.
    #[tokio::test(start_paused = true)]
    async fn a_networkmanager_gone_inside_a_hole_is_asked_about_at_the_hole() {
        let hole = |at| (at, SignalItem::Resubscribed);
        let asked_at_the_hole = || vec!["marker", "nm has owner", "read", "read"];
        for (case, answers, items, reading, log_want, taken_at) in [
            (
                "gone, beside an idle networkd",
                vec![Ok(true), Ok(false)],
                vec![hole(30)],
                idle as fn() -> Vec<NetworkdLink>,
                asked_at_the_hole(),
                Some(40),
            ),
            (
                "gone, beside a networkd that stays undecided",
                vec![Ok(true), Ok(false)],
                vec![hole(35)],
                undecided,
                vec![
                    "read",
                    "read",
                    "read",
                    "marker",
                    "nm has owner",
                    "read",
                    "read",
                ],
                Some(45),
            ),
            (
                "there",
                vec![Ok(true), Ok(true)],
                vec![hole(30)],
                idle,
                vec!["marker", "nm has owner", "read", "read", "read"],
                None,
            ),
            (
                "unanswered",
                vec![Ok(true), Err(timed_out()), Ok(true)],
                vec![hole(30)],
                idle,
                vec![
                    "marker",
                    "nm has owner",
                    "read",
                    "nm has owner",
                    "read",
                    "read",
                ],
                None,
            ),
            (
                "back within the grace period",
                vec![Ok(true), Ok(false)],
                vec![hole(30), sign(35, NM_STARTS)],
                idle,
                vec![
                    "marker",
                    "nm has owner",
                    "read",
                    "org.freedesktop.NetworkManager owned",
                    "read",
                    "read",
                ],
                None,
            ),
        ] {
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover_ruled(
                RuleIn::Now,
                LinkBackend::NetworkManager,
                answers,
                at_seconds(items),
                (0..10).map(|_| Ok(reading())).collect(),
                // Past the idle re-reads at 90 s and 150 s, short of the
                // next.
                Duration::from_secs(160),
            )
            .await;
            let mut want = vec!["subscribe", "rule installed", "read", "nm has owner"];
            want.extend(log_want);
            assert_eq!(log, want, "{case}");
            assert_eq!(
                taken.map(|links| (links, started.elapsed())),
                taken_at.map(|at| (names(&reading()), Duration::from_secs(at))),
                "{case}: {log:?}"
            );
        }
    }

    /// Without the takeover watch's rule there is no hole, so the watch asks
    /// about `NetworkManager`'s name where it can (#1724, #1725 review).
    /// Beside an idle networkd, read first at the rule's deadline (10 s) and
    /// asked about then, with `NetworkManager` gone after that:
    ///
    /// - a rule that lands late (15 s) is a hole too, and asks: taken at
    ///   25 s, the end of the grace period that answer starts, where the
    ///   rule is in and the last question answered, so nothing is asked;
    /// - on a bus that refuses the rule for good, the question 10 s after
    ///   the last read (20 s) finds no owner, without reading the idle
    ///   networkd (the #1738 review, LOW-3), and the end of the grace period
    ///   it starts asks once more before it reads (LOW-2): taken at 30 s.
    ///   Until #1710 the idle re-read asked, a minute after the last read
    ///   (70 s), and the list was taken at 80 s.
    ///
    /// **Falsification:** read the rule landing as networkd changing hands
    /// (`Woken::Sign`) and the first case does not end; drop the question on
    /// its timer without the rule, or ask it and ignore the answer, and the
    /// second ends at 80 s at the earliest (the watch before #1710).
    #[tokio::test(start_paused = true)]
    async fn without_the_rule_the_takeover_watch_asks_when_it_lands_or_on_a_timer() {
        for (case, rule, log_want, taken_at) in [
            (
                "the rule lands late",
                RuleIn::At(15),
                vec!["rule installed @15s", "nm has owner", "read", "read"],
                25,
            ),
            (
                "a bus that refuses the rule",
                RuleIn::Never,
                vec!["nm has owner", "nm has owner", "read"],
                30,
            ),
        ] {
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover_ruled(
                rule,
                LinkBackend::NetworkManager,
                vec![Ok(true), Ok(false), Ok(false)],
                futures_util::stream::empty(),
                (0..10).map(|_| Ok(idle())).collect(),
                Duration::from_secs(140),
            )
            .await;
            let mut want = vec!["subscribe", "read", "nm has owner"];
            want.extend(log_want);
            assert_eq!(log, want, "{case}");
            assert_eq!(
                taken.map(|links| (links, started.elapsed())),
                Some((names(&idle()), Duration::from_secs(taken_at))),
                "{case}: {log:?}"
            );
        }
    }

    /// While `NetworkManager`'s grace period runs, a no-owner answer does
    /// not restart it: it runs from the loss the watch saw (#1725 review,
    /// NIT 1). `NetworkManager` is lost at 55 s, so its grace period ends at
    /// 65 s:
    ///
    /// - a hole at 58 s asks, since #1710 (until then the question was
    ///   asked only while the watch took `NetworkManager` to hold its name),
    ///   finds no owner, and reads networkd, by the `NetworkManager` rule;
    /// - the idle re-read at 60 s (the review's T3) reads networkd and asks
    ///   nothing: the rule is in, and the watch's last question was
    ///   answered.
    ///
    /// Either way networkd is read again at 65 s, by the rule from no
    /// source, and takes the list. A `NetworkManager` back inside such a
    /// hole is `a_question_finds_a_networkmanager_back_that_no_owner_change_reached`.
    ///
    /// **Falsification:** restart the grace period on a no-owner answer
    /// from `NmName::Lost` and the list is taken at 68 s.
    #[tokio::test(start_paused = true)]
    async fn inside_networkmanagers_grace_period_a_question_does_not_restart_it() {
        for (case, items, log_want) in [
            (
                "a hole at 58 s",
                vec![sign(55, NM_LOST), (58, SignalItem::Resubscribed)],
                vec![
                    "org.freedesktop.NetworkManager lost",
                    "marker",
                    "nm has owner",
                    "read",
                ],
            ),
            (
                "the idle re-read at 60 s",
                vec![sign(55, NM_LOST)],
                vec!["org.freedesktop.NetworkManager lost", "read"],
            ),
        ] {
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover_ruled(
                RuleIn::Now,
                LinkBackend::NetworkManager,
                vec![Ok(true), Ok(false), Ok(false)],
                at_seconds(items),
                (0..10).map(|_| Ok(idle())).collect(),
                NETWORKD_IDLE_RECHECK * 10,
            )
            .await;
            assert_eq!(taken, Some(names(&idle())), "{case}: {log:?}");
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(65),
                "{case}: {log:?}"
            );
            let mut want = vec!["subscribe", "rule installed", "read", "nm has owner"];
            want.extend(log_want);
            want.push("read");
            assert_eq!(log, want, "{case}");
        }
    }

    // --- a networkd that stops managing its links while it runs (#1724, #1726) ---

    /// [`drive_fallback_beside`] on a bus with the rule and a first read
    /// that finds networkd managing a link, with `listen`'s `verdicts`, the
    /// answers to the `NetworkManager` question (`nm_owner`) and the reads
    /// of networkd (`networkd`) and of `NetworkManager` (`nm`) after it
    /// scripted. Returns what the watch ended with, if it did within ten
    /// minutes, and its record after the first read.
    async fn drive_verdicts(
        items: Vec<(u64, SignalItem)>,
        verdicts: Vec<(u64, Manages)>,
        nm_owner: Vec<Result<bool, hytte_bus::BusError>>,
        networkd: Vec<Result<Vec<NetworkdLink>>>,
        nm: Vec<NmRead>,
    ) -> (Option<(Handover, Vec<String>, Duration)>, Vec<String>) {
        let script = StopScript {
            rule: RuleIn::Now,
            items,
            start: Ok(managing()),
            owner: Vec::new(),
            verdicts,
            nm_owner,
            networkd: Some(networkd),
            nm,
        };
        let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
        assert_eq!(
            log[..3],
            ["subscribe", "rule installed", "first read of networkd @0s"],
            "{log:?}"
        );
        (ended, log[3..].to_vec())
    }

    /// While networkd is the source, `listen`'s poll is what sees it stop
    /// managing its links without changing hands (the device an operator's
    /// `.network` file matched unplugged, or the file removed and
    /// `networkctl reload`), and its verdict moves the stop watch to the
    /// check a `NetworkManager` start makes (#1726; #1724 read networkd on a
    /// minute's timer instead):
    ///
    /// - networkd manages nothing from 120 s: the poll says so then, the bus
    ///   says `NetworkManager` has its name, networkd is read, and
    ///   `NetworkManager`, read next, takes the list at 120 s, handed over
    ///   because networkd manages nothing. The minute's timer took up to
    ///   60 s for that; the poll takes up to 5 s.
    /// - networkd manages a link again by the time the check reads it: it is
    ///   kept, and the verdict, seen once, moves nothing more.
    /// - the check reads a link networkd has not decided about: it does not
    ///   switch on that reading, and reads networkd again 10 s later, as any
    ///   check does.
    /// - undecided for good, from a managed link (the verdict at 60 s is
    ///   `NotYet`): the verdict leaving `Yes` moves the watch as a `No`
    ///   does, and the check reads networkd as managing nothing after its
    ///   fast re-reads (70, 80, 90 s, #1718 review), so `NetworkManager`
    ///   takes the list 30 s after the verdict. #1725 handed it over at the
    ///   same point after its minute re-read (90 s); the first shape of
    ///   #1727 kept it on networkd, since it ignored an undecided verdict.
    /// - a `No` that comes while the watch is in a check for a
    ///   `NetworkManager` start (35 s, between the undecided read at 30 s and
    ///   the one at 40 s, which finds a link managed) waits for the watch:
    ///   it moves it once the check is back in `Running`, at 40 s.
    ///
    /// **Falsification:** wait in `Running` for a sign alone and no case
    /// asks or reads anything after its first read; keep a networkd that
    /// manages nothing (`Manages::No` to `Running` in
    /// `Fallback::after_checking`) and neither the first nor the last ends;
    /// let the edge ignore `NotYet` (wait for `Manages::No` alone) and the
    /// undecided-for-good case does not end; mark the verdict seen when the
    /// watch enters `Running` and the last does not end.
    #[tokio::test(start_paused = true)]
    async fn a_networkd_that_stops_managing_beside_networkmanager_gives_the_list_back() {
        let ended = |at| Some((Handover::ManagesNothing, vec!["nm0".to_owned()], at));
        for (case, items, verdicts, networkd, nm, want_ended, want) in [
            (
                "stops managing",
                Vec::new(),
                vec![(120, Manages::No)],
                vec![Ok(idle())],
                vec![nm_links()],
                ended(Duration::from_secs(120)),
                vec![
                    "verdict No @120s",
                    "nm has owner @120s",
                    "read networkd @120s",
                    "read nm @120s",
                ],
            ),
            (
                "managing again by the check",
                Vec::new(),
                vec![(60, Manages::No)],
                vec![Ok(managing())],
                Vec::new(),
                None,
                vec!["verdict No @60s", "nm has owner @60s", "read networkd @60s"],
            ),
            (
                "undecided at the check",
                Vec::new(),
                vec![(60, Manages::No)],
                vec![Ok(undecided()), Ok(managing())],
                Vec::new(),
                None,
                vec![
                    "verdict No @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "read networkd @70s",
                ],
            ),
            (
                "undecided for good",
                Vec::new(),
                vec![(60, Manages::NotYet)],
                std::iter::repeat_with(|| Ok(undecided())).take(4).collect(),
                vec![nm_links()],
                ended(Duration::from_secs(90)),
                vec![
                    "verdict NotYet @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "read networkd @70s",
                    "read networkd @80s",
                    "read networkd @90s",
                    "read nm @90s",
                ],
            ),
            (
                "sent during a check",
                vec![sign(30, NM_STARTS)],
                vec![(35, Manages::No)],
                vec![Ok(undecided()), Ok(managing()), Ok(idle())],
                vec![nm_links()],
                ended(Duration::from_secs(40)),
                vec![
                    "org.freedesktop.NetworkManager owned",
                    "read networkd @30s",
                    "verdict No @35s",
                    "read networkd @40s",
                    "nm has owner @40s",
                    "read networkd @40s",
                    "read nm @40s",
                ],
            ),
        ] {
            let (ended, log) = drive_verdicts(items, verdicts, vec![Ok(true)], networkd, nm).await;
            assert_eq!(ended, want_ended, "{case}: {log:?}");
            assert_eq!(log, want, "{case}");
        }
    }

    /// The stop watch acts on each change of the poll's verdict once (#1726),
    /// a change from `NotYet` to `No` included (the orchestrator's decision
    /// on #1727, which replaced acting once per departure from `Yes`):
    ///
    /// - one departure, two verdicts (was "one departure, seen"): `NotYet` at
    ///   60 s asks and checks, and the check reads a link networkd manages,
    ///   so networkd is kept. The poll then goes from `NotYet` to `No` (65 s)
    ///   without coming back to `Yes`: a change the watch has not seen, so it
    ///   asks and checks again, and this check, finding none managed, hands
    ///   the list to `NetworkManager` at 65 s. Under the once-per-departure
    ///   rule that `No` woke nothing, and the list moved only at the next
    ///   departure (75 s), after the return to `Yes` (70 s); here the watch
    ///   has ended before either is sent.
    /// - a departure begun while the watch is in a check: `No` at 60 s, the
    ///   check reads an undecided link, and while it waits to read again the
    ///   poll comes back to `Yes` (63 s) and leaves it again (66 s). The
    ///   check reads a managed link at 70 s and goes back to `Running`,
    ///   where the `No` is waiting, unseen: it asks and checks at once, and
    ///   `NetworkManager` takes the list at 70 s. That is the time it took
    ///   under the once-per-departure rule too: both rules send both
    ///   changes, and the watch sees the latest on its return.
    ///
    /// **Falsification:** send only when the verdict leaves `Yes` or comes
    /// back to it (the rule at `1c4c1bdc`) and the first case asks nothing
    /// at 65 s and hands over at 75 s; wait on the verdict's level rather
    /// than a change and the first asks and reads at 60 s until the script
    /// runs out; let the edge ignore `NotYet` and the first case asks
    /// nothing at 60 s.
    #[tokio::test(start_paused = true)]
    async fn the_stop_watch_acts_on_each_change_of_the_polls_verdict_once() {
        let ended = |at| Some((Handover::ManagesNothing, vec!["nm0".to_owned()], at));
        for (case, verdicts, networkd, want_ended, want) in [
            (
                "one departure, two verdicts",
                vec![
                    (60, Manages::NotYet),
                    (65, Manages::No),
                    (70, Manages::Yes),
                    (75, Manages::No),
                ],
                vec![Ok(managing()), Ok(idle())],
                ended(Duration::from_secs(65)),
                vec![
                    "verdict NotYet @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict No @65s",
                    "nm has owner @65s",
                    "read networkd @65s",
                    "read nm @65s",
                ],
            ),
            (
                "a departure begun during a check",
                vec![(60, Manages::No), (63, Manages::Yes), (66, Manages::No)],
                vec![Ok(undecided()), Ok(managing()), Ok(idle())],
                ended(Duration::from_secs(70)),
                vec![
                    "verdict No @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict Yes @63s",
                    "verdict No @66s",
                    "read networkd @70s",
                    "nm has owner @70s",
                    "read networkd @70s",
                    "read nm @70s",
                ],
            ),
        ] {
            let (ended, log) = drive_verdicts(
                Vec::new(),
                verdicts,
                vec![Ok(true), Ok(true)],
                networkd,
                vec![nm_links()],
            )
            .await;
            assert_eq!(ended, want_ended, "{case}: {log:?}");
            assert_eq!(log, want, "{case}");
        }
    }

    /// A check that keeps networkd on a link the poll never saw managed is
    /// followed by another when the poll goes on from `NotYet` to `No`, and
    /// that one hands the list over (the orchestrator's decision on #1727).
    /// The poll's verdict leaves `Yes` for `NotYet` (60 s), the check reads
    /// the link managed and goes back to `Running`, and networkd lets it go
    /// again before the next poll, which finds none managed and none
    /// undecided: `No` (65 s) without passing `Yes`.
    ///
    /// - the change after the check: `No` at 65 s asks and checks, and
    ///   `NetworkManager` takes the list at 65 s;
    /// - the change during the check: the check's first read finds the link
    ///   still undecided, `No` comes at 65 s while it waits to read again,
    ///   and the read at 70 s finds the link managed, so the check goes back
    ///   to `Running`, where the `No` is waiting: it asks and checks, and
    ///   `NetworkManager` takes the list at 70 s.
    ///
    /// Under the once-per-departure rule (`1c4c1bdc`) neither `No` was sent,
    /// so nothing more was asked or read, and the list stayed on a networkd
    /// that manages nothing, beside a running `NetworkManager`, for the ten
    /// minutes the harness runs (until the verdict next left `Yes`, either
    /// daemon restarted, or the subscription had a hole).
    ///
    /// **Falsification:** send only when the verdict leaves `Yes` or comes
    /// back to it (the rule at `1c4c1bdc`) and neither case ends; let the
    /// edge ignore `NotYet` and neither asks anything at all.
    #[tokio::test(start_paused = true)]
    async fn a_no_after_a_check_that_kept_networkd_on_an_undecided_verdict_hands_over() {
        let ended = |at| Some((Handover::ManagesNothing, vec!["nm0".to_owned()], at));
        for (case, networkd, want_ended, want) in [
            (
                "the change after the check",
                vec![Ok(managing()), Ok(idle())],
                ended(Duration::from_secs(65)),
                vec![
                    "verdict NotYet @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict No @65s",
                    "nm has owner @65s",
                    "read networkd @65s",
                    "read nm @65s",
                ],
            ),
            (
                "the change during the check",
                vec![Ok(undecided()), Ok(managing()), Ok(idle())],
                ended(Duration::from_secs(70)),
                vec![
                    "verdict NotYet @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict No @65s",
                    "read networkd @70s",
                    "nm has owner @70s",
                    "read networkd @70s",
                    "read nm @70s",
                ],
            ),
        ] {
            let (ended, log) = drive_verdicts(
                Vec::new(),
                vec![(60, Manages::NotYet), (65, Manages::No)],
                vec![Ok(true), Ok(true)],
                networkd,
                vec![nm_links()],
            )
            .await;
            assert_eq!(ended, want_ended, "{case}: {log:?}");
            assert_eq!(log, want, "{case}");
        }
    }

    /// A link briefly undecided (`Yes`, then `NotYet`, then `Yes` again: a
    /// link `pending` for a moment, or a `Describe` that failed once) does
    /// not switch (orchestrator's decision on #1727). The change to `NotYet`
    /// moves the watch to the check, once, the return to `Yes` moves
    /// nothing, and the check does not switch on an undecided reading:
    ///
    /// - managed again by the check: networkd is kept at once, and the
    ///   poll's return to `Yes` (65 s) moves nothing;
    /// - still undecided at the check: networkd is read again on the
    ///   check's back-off (70 s), managed then, and kept.
    ///
    /// Either way `NetworkManager` is never read, and nothing is asked after
    /// the one question.
    ///
    /// **Falsification:** read an undecided reading as none managed
    /// (`Manages::NotYet` to `ReadNmForIdle` in `Fallback::after_checking`)
    /// and the second case reads `NetworkManager` at 60 s; let the edge
    /// ignore `NotYet` and neither case asks or reads anything.
    #[tokio::test(start_paused = true)]
    async fn a_link_briefly_undecided_does_not_switch() {
        for (case, networkd, want) in [
            (
                "managed again by the check",
                vec![Ok(managing())],
                vec![
                    "verdict NotYet @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict Yes @65s",
                ],
            ),
            (
                "still undecided at the check",
                vec![Ok(undecided()), Ok(managing())],
                vec![
                    "verdict NotYet @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict Yes @65s",
                    "read networkd @70s",
                ],
            ),
        ] {
            let (ended, log) = drive_verdicts(
                Vec::new(),
                vec![(60, Manages::NotYet), (65, Manages::Yes)],
                vec![Ok(true)],
                networkd,
                Vec::new(),
            )
            .await;
            assert_eq!(ended, None, "{case}: {log:?}");
            assert_eq!(log, want, "{case}");
        }
    }

    /// A `No` the poll takes back before the stop watch looks is not seen
    /// (#1726): the channel holds the latest verdict only, so a `No` and a
    /// `Yes` sent with nothing awaited between them wake the watch once, on
    /// the `Yes`, and nothing is asked. That is what the watch is for: a
    /// networkd that is back to managing a link needs no switch, and one
    /// that lets it go again sends a new `No`. In the daemon two verdicts
    /// are a poll, 5 s, apart, so only a watch busy for that long elsewhere
    /// (a check, which reads networkd itself) can miss one. The control: a
    /// second between them, and the `No` is seen.
    ///
    /// **Falsification:** queue every verdict for the watch (a channel that
    /// keeps them all) and the first case asks at 60 s.
    #[tokio::test(start_paused = true)]
    async fn a_no_the_poll_takes_back_before_the_watch_looks_is_not_seen() {
        for (case, verdicts, networkd, want) in [
            (
                "taken back at once",
                vec![(60, Manages::No), (60, Manages::Yes)],
                Vec::new(),
                vec!["verdict No @60s", "verdict Yes @60s"],
            ),
            (
                "the control: taken back a second later",
                vec![(60, Manages::No), (61, Manages::Yes)],
                vec![Ok(managing())],
                vec![
                    "verdict No @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "verdict Yes @61s",
                ],
            ),
        ] {
            let (ended, log) =
                drive_verdicts(Vec::new(), verdicts, vec![Ok(true)], networkd, Vec::new()).await;
            assert_eq!(ended, None, "{case}: {log:?}");
            assert_eq!(log, want, "{case}");
        }
    }

    /// With no `NetworkManager`, the poll's verdict that networkd manages
    /// nothing costs one question and no read (#1726): there is nothing to
    /// hand the list to, and the start-up probe keeps such a networkd on
    /// that host. Each case is read and asked only as its record says, in
    /// ten minutes, and nothing is said at `info!` or `warn!`:
    ///
    /// - networkd stops managing its link at 60 s;
    /// - networkd manages nothing from the start: the watch's first read
    ///   reads `NetworkManager` and finds it not running, and the poll's
    ///   first verdict, which `listen` sends as the watch starts, is the one
    ///   question. The channel starts at `Yes`, so a first verdict that
    ///   networkd manages a link asks nothing (every other test here);
    /// - the bus cannot say: the check goes ahead, the direction that
    ///   cannot leave #1724 in place, and its read of `NetworkManager` finds
    ///   it not running, so networkd stays the source and nothing follows.
    ///
    /// **Falsification:** check networkd whatever the bus answers and the
    /// first two cases read it; read an unanswered question as no owner and
    /// the third reads nothing; say the question's answer at `info!` and
    /// lines are recorded.
    #[tokio::test(start_paused = true)]
    async fn without_networkmanager_the_polls_verdict_asks_once_and_reads_nothing() {
        for (case, start, nm_owner, verdicts, networkd, nm, want) in [
            (
                "managing, then nothing",
                Ok(managing()),
                Vec::new(),
                vec![(60, Manages::No)],
                Vec::new(),
                Vec::new(),
                vec![
                    "subscribe",
                    "rule installed",
                    "first read of networkd @0s",
                    "verdict No @60s",
                    "nm has owner @60s",
                ],
            ),
            (
                "managing nothing from the start",
                Ok(idle()),
                Vec::new(),
                vec![(0, Manages::No)],
                Vec::new(),
                vec![nm_not_running()],
                vec![
                    "subscribe",
                    "verdict No @0s",
                    "rule installed",
                    "first read of networkd @0s",
                    "read nm @0s",
                    "nm has owner @0s",
                ],
            ),
            (
                "the bus could not say",
                Ok(managing()),
                vec![Err(timed_out())],
                vec![(60, Manages::No)],
                vec![Ok(idle())],
                vec![nm_not_running()],
                vec![
                    "subscribe",
                    "rule installed",
                    "first read of networkd @0s",
                    "verdict No @60s",
                    "nm has owner @60s",
                    "read networkd @60s",
                    "read nm @60s",
                ],
            ),
        ] {
            let (captured, guard) = hytte_config::test_support::capture();
            let script = StopScript {
                rule: RuleIn::Now,
                items: Vec::new(),
                start,
                owner: Vec::new(),
                verdicts,
                nm_owner,
                networkd: Some(networkd),
                nm,
            };
            let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
            drop(guard);
            assert!(ended.is_none(), "{case}: {log:?}");
            assert_eq!(log, want, "{case}");
            let said: Vec<String> = [tracing::Level::INFO, tracing::Level::WARN]
                .into_iter()
                .flat_map(|level| captured.messages_at(level))
                .collect();
            let quiet = if case == "the bus could not say" {
                // The check's own steps are said as a check says them.
                said.len() == 2
                    && said[0].contains("manages none of its links")
                    && said[1].contains("not running after all")
            } else {
                said.is_empty()
            };
            assert!(quiet, "{case}: {said:?}");
        }
    }

    /// The check a verdict leads to is said as a check is, not as the
    /// watch's start-up reads (#1726): a networkd found managing nothing
    /// beside a `NetworkManager` that holds its name is an `info!` line,
    /// once, before `NetworkManager` takes the list, even when no sign has
    /// moved the watch since it started.
    ///
    /// **Falsification:** leave `starting` set after a verdict and the line
    /// is said at `debug!`, as a start-up's.
    #[tokio::test(start_paused = true)]
    async fn the_check_a_verdict_leads_to_is_said_as_a_check() {
        let (captured, guard) = hytte_config::test_support::capture();
        let (ended, log) = drive_verdicts(
            Vec::new(),
            vec![(60, Manages::No)],
            vec![Ok(true)],
            vec![Ok(idle())],
            vec![nm_links()],
        )
        .await;
        drop(guard);
        assert!(ended.is_some(), "{log:?}");
        let infos = captured.messages_at(tracing::Level::INFO);
        assert_eq!(infos.len(), 1, "{infos:?}");
        assert!(infos[0].contains("manages none of its links"), "{infos:?}");
    }

    /// On a bus that refuses the watch's rule, the poll's verdict still
    /// moves the stop watch (#1726): its question goes to the bus and needs
    /// no sign, where #1724's re-read had to follow `NetworkManager`'s name
    /// and so did not run there. The first read goes out at the rule's
    /// deadline (10 s) and networkd's owner is asked on the timer (20 s), as
    /// before; the verdict at 25 s asks, checks, and `NetworkManager` takes
    /// the list.
    ///
    /// **Falsification:** wait for the verdict only while the rule is in and
    /// the watch asks for networkd's owner again at 30 s, past the script.
    #[tokio::test(start_paused = true)]
    async fn on_a_bus_that_refuses_the_rule_the_polls_verdict_still_moves_the_stop_watch() {
        let script = StopScript {
            rule: RuleIn::Never,
            items: Vec::new(),
            start: Ok(managing()),
            owner: vec![Ok(true)],
            verdicts: vec![(25, Manages::No)],
            nm_owner: vec![Ok(true)],
            networkd: Some(vec![Ok(idle())]),
            nm: vec![nm_links()],
        };
        let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(25)
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "first read of networkd @10s",
                "has owner @20s",
                "verdict No @25s",
                "nm has owner @25s",
                "read networkd @25s",
                "read nm @25s",
            ]
        );
    }

    // --- a rule lost on a reconnect and refused on the new connection (#1710) ---

    /// How many entries of `log` start with `prefix`.
    fn count_of(log: &[String], prefix: &str) -> usize {
        log.iter().filter(|l| l.starts_with(prefix)).count()
    }

    /// **The #1727 review's case.** The stop watch's rule is in, and is lost
    /// at 30 s on a reconnect whose rebuild the bus refuses for good, so no
    /// `Resubscribed` marker comes. Since #1710 the loss puts the watch's
    /// `Running` wait on its timer: it asks for networkd's owner 10 s after
    /// the loss and every 10 s after that, and a networkd that has stopped
    /// by then (here between the questions at 40 s and 50 s) is replaced at
    /// the end of the grace period that answer starts, once a last question
    /// there finds it still away (the #1738 review, LOW-2). The loss itself
    /// asks nothing. Until #1710 the watch went on counting the rule as in
    /// and waited for a loss that could not reach it, so the list stayed on
    /// networkd's dead links for the session (the review's S1; before #1726
    /// a minute re-read handed it over at about 70 s).
    ///
    /// **Falsification:** remove the loss arm from `OwnerRule::with_rule`, or
    /// read the rule as in once it has landed (`is_installed` latched), and
    /// the watch never ends; make the loss ask at once and the record gains
    /// a question at 30 s.
    #[tokio::test(start_paused = true)]
    async fn a_stop_watchs_rule_lost_on_a_reconnect_asks_on_a_timer() {
        let (ended, log) = drive_fallback_ruled(
            RuleIn::Script(&[(0, true), (30, false)]),
            Vec::new(),
            vec![Ok(true), Ok(false), Ok(false)],
            vec![nm_links()],
            NETWORKD_IDLE_RECHECK * 10,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(60))),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "rule out @30s",
                "has owner @40s",
                "has owner @50s",
                "has owner @60s",
                "read nm @60s",
            ]
        );
    }

    /// A rule lost on an ordinary reconnect is back within the first
    /// interval, behind its `Resubscribed` marker, and the marker is the
    /// hole: the stop watch reads networkd at 35 s and waits with the rule
    /// in again, asking nothing on a timer. Neither the loss nor the return
    /// asks or reads anything of its own (the #1710 design's rule: losing
    /// the rule switches on the fallback, and is no hole to re-read), so the
    /// reconnect costs the one read the marker asks for. networkd losing its
    /// name at 100 s then reaches the watch, as on a rule that never went.
    ///
    /// **Falsification:** read the rule's return as a hole of its own, as a
    /// first landing is, and networkd is read twice at 35 s; read the rule
    /// as out for good after a loss and the watch asks for networkd's owner
    /// at 45 s, which the script does not answer.
    #[tokio::test(start_paused = true)]
    async fn a_stop_watchs_rule_lost_and_back_is_read_at_its_marker_alone() {
        let (ended, log) = drive_fallback_ruled(
            RuleIn::Script(&[(0, true), (30, false), (35, true)]),
            vec![(35, SignalItem::Resubscribed), sign(100, LOST)],
            Vec::new(),
            vec![nm_links()],
            NETWORKD_IDLE_RECHECK * 10,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(110))),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "rule out @30s",
                "rule installed @35s",
                "marker",
                "read networkd @35s",
                "org.freedesktop.network1 lost",
                "read nm @110s",
            ]
        );
    }

    /// A rule lost for good costs the stop watch one question every 10 s for
    /// as long as it stays out, and nothing more: it sees the loss once, and
    /// does not wait for the rule to go again until the rule is back
    /// (`hytte-bus`'s "In a loop" rule). Ten minutes of it: the loss at 30 s,
    /// 55 questions that find networkd running (40 s to 580 s), the one at
    /// 590 s that does not, and the one at the end of its grace period
    /// (600 s) that finds it still away (the #1738 review, LOW-2).
    ///
    /// **Falsification:** wait for the rule to go on every pass once it has
    /// landed (`self.landed` for `self.sub.is_subscribed()` in
    /// `OwnerRule::with_rule`) and the watch spins at 30 s, which
    /// [`RULE_OUT_LIMIT`] turns into a failure.
    #[tokio::test(start_paused = true)]
    async fn a_stop_watch_whose_rule_is_out_for_good_does_not_spin() {
        let mut owner: Vec<_> = (0..55).map(|_| Ok(true)).collect();
        owner.extend([Ok(false), Ok(false)]);
        let (ended, log) = drive_fallback_ruled(
            RuleIn::Script(&[(0, true), (30, false)]),
            Vec::new(),
            owner,
            vec![nm_links()],
            NETWORKD_IDLE_RECHECK * 11,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(600))),
            "{log:?}"
        );
        assert_eq!(count_of(&log, "rule out"), 1, "{log:?}");
        assert_eq!(count_of(&log, "has owner"), 57, "{log:?}");
        assert_eq!(log.len(), 3 + 1 + 57 + 1, "{log:?}");
    }

    /// Without its rule the stop watch is not told that `NetworkManager` has
    /// started either. So beside a networkd that `listen`'s poll last found
    /// managing no link, each question on the timer that finds networkd
    /// running goes on to the one a verdict asks, and a `NetworkManager`
    /// there is checked for and takes the list (#1710, from the #1718
    /// review: until then it was seen only once networkd stopped, or the
    /// poll's verdict next changed). networkd manages nothing from the
    /// start, the poll says so, and `NetworkManager`, not running then,
    /// starts unseen:
    ///
    /// - the rule never lands: the first read at its deadline (10 s), the
    ///   verdict at 12 s finds no `NetworkManager`, and the timer's question
    ///   at 22 s finds one;
    /// - the rule is lost at 30 s: the verdict at 5 s finds none, and the
    ///   timer's first question after the loss (40 s) finds one.
    ///
    /// With the rule in there is no timer: `NetworkManager` starting is a
    /// sign.
    ///
    /// **Falsification:** leave the timer's question at networkd's owner
    /// (the watch before #1710) and neither case ends within ten minutes;
    /// ask on the timer whatever the poll last said and
    /// `a_stop_watch_whose_rule_never_lands_asks_on_a_timer` gains questions.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_the_stop_watch_asks_about_networkmanager_beside_an_idle_networkd() {
        for (case, rule, verdict_at, log_want, taken_at) in [
            (
                "the rule never lands",
                RuleIn::Never,
                12,
                vec![
                    "subscribe",
                    "first read of networkd @10s",
                    "read nm @10s",
                    "verdict No @12s",
                    "nm has owner @12s",
                    "has owner @22s",
                    "nm has owner @22s",
                    "read networkd @22s",
                    "read nm @22s",
                ],
                22,
            ),
            (
                "the rule is lost at 30 s",
                RuleIn::Script(&[(0, true), (30, false)]),
                5,
                vec![
                    "subscribe",
                    "rule installed @0s",
                    "first read of networkd @0s",
                    "read nm @0s",
                    "verdict No @5s",
                    "nm has owner @5s",
                    "rule out @30s",
                    "has owner @40s",
                    "nm has owner @40s",
                    "read networkd @40s",
                    "read nm @40s",
                ],
                40,
            ),
        ] {
            let script = StopScript {
                rule,
                items: Vec::new(),
                start: Ok(idle()),
                owner: (0..60).map(|_| Ok(true)).collect(),
                verdicts: vec![(verdict_at, Manages::No)],
                nm_owner: vec![Ok(false), Ok(true)],
                networkd: Some(vec![Ok(idle())]),
                nm: vec![nm_not_running(), nm_links()],
            };
            let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
            assert_eq!(
                ended,
                Some((
                    Handover::ManagesNothing,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(taken_at)
                )),
                "{case}: {log:?}"
            );
            assert_eq!(log, log_want, "{case}");
        }
    }

    /// **The #1725 re-check's first case.** From `NetworkManager`, beside an
    /// idle networkd, the takeover watch's rule is lost at 30 s on a
    /// reconnect whose rebuild the bus refuses, so no hole comes, and
    /// `NetworkManager` gives its name up unseen. Since #1710 the watch asks
    /// 10 s after the loss whether `NetworkManager` still has its name: no
    /// owner (40 s) starts the grace period, and at its end (50 s) the watch
    /// asks again, finds none, and networkd takes the list by the rule from
    /// no source. The idle networkd is not read for the question (the #1738
    /// review, LOW-3). Until #1710 the rule still counted as in, so the idle
    /// re-read asked nothing, and the loss was not seen for the session (the
    /// re-check: not taken in ten minutes).
    ///
    /// **Falsification:** read the rule as in once it has landed (the latched
    /// flag) and the watch never ends; drop the question on its timer
    /// without the rule and the idle re-read (60 s) asks, so the list is
    /// taken at 70 s; read networkd on that timer too (#1710 as first built)
    /// and the record gains a read at 40 s.
    #[tokio::test(start_paused = true)]
    async fn a_takeover_watchs_rule_lost_on_a_reconnect_asks_about_networkmanager() {
        let started = tokio::time::Instant::now();
        let (taken, log) = drive_takeover_ruled(
            RuleIn::Script(&[(0, true), (30, false)]),
            LinkBackend::NetworkManager,
            vec![Ok(true), Ok(false), Ok(false)],
            futures_util::stream::empty(),
            (0..10).map(|_| Ok(idle())).collect(),
            NETWORKD_IDLE_RECHECK * 10,
        )
        .await;
        assert_eq!(taken, Some(names(&idle())), "{log:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(50), "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "read",
                "nm has owner",
                "rule out @30s",
                "nm has owner",
                "nm has owner",
                "read",
            ]
        );
    }

    /// A takeover watch's rule lost on an ordinary reconnect and back at
    /// 35 s, behind its marker: the marker is the hole, which asks about
    /// `NetworkManager` and reads networkd as any hole does, and from then
    /// on the watch waits with the rule in. Nothing is read 10 s after the
    /// loss, and the idle re-read at 95 s asks nothing. Neither the loss nor
    /// the return asks or reads anything of its own (#1710).
    ///
    /// **Falsification:** read the rule as out for good after a loss and
    /// the watch reads (and asks) 10 s after the hole; read the return as a
    /// hole of its own and the hole is asked about and read twice; make the
    /// loss ask or read at once and the record gains them at 30 s.
    #[tokio::test(start_paused = true)]
    async fn a_takeover_watchs_rule_lost_and_back_is_read_at_its_marker_alone() {
        let (taken, log) = drive_takeover_ruled(
            RuleIn::Script(&[(0, true), (30, false), (35, true)]),
            LinkBackend::NetworkManager,
            Vec::new(),
            at_seconds(vec![(35, SignalItem::Resubscribed)]),
            (0..10).map(|_| Ok(idle())).collect(),
            // Past the idle re-read a minute after the hole, short of the
            // next.
            Duration::from_secs(140),
        )
        .await;
        assert_eq!(taken, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "read",
                "nm has owner",
                "rule out @30s",
                "rule installed @35s",
                "marker",
                "nm has owner",
                "read",
                "read",
            ]
        );
    }

    /// A rule lost for good costs the takeover watch one question about
    /// `NetworkManager` every 10 s for as long as it stays out, and nothing
    /// more: it sees the loss once, and does not wait for the rule to go
    /// again until the rule is back. Ten minutes of it, beside an idle
    /// networkd and a `NetworkManager` that holds its name: the start-up read
    /// and question, the loss at 30 s, a question at 40 s, 50 s, and so on to
    /// 600 s, and the idle networkd read a minute apart, as with the rule
    /// (the #1738 review, LOW-3: #1710 as first built read it every 10 s).
    ///
    /// **Falsification:** wait for the rule to go on every pass once it has
    /// landed (`self.landed` for `self.sub.is_subscribed()` in
    /// `OwnerRule::with_rule`) and the watch spins at 30 s, which
    /// [`RULE_OUT_LIMIT`] turns into a failure; read the idle networkd on the
    /// question's timer and it is read 58 times.
    #[tokio::test(start_paused = true)]
    async fn a_takeover_watch_whose_rule_is_out_for_good_does_not_spin() {
        let (taken, log) = drive_takeover_ruled(
            RuleIn::Script(&[(0, true), (30, false)]),
            LinkBackend::NetworkManager,
            Vec::new(),
            futures_util::stream::empty(),
            (0..100).map(|_| Ok(idle())).collect(),
            Duration::from_secs(605),
        )
        .await;
        assert_eq!(taken, None, "{log:?}");
        assert_eq!(count_of(&log, "rule out"), 1, "{log:?}");
        assert_eq!(count_of(&log, "read"), 1 + 10, "{log:?}");
        assert_eq!(count_of(&log, "nm has owner"), 1 + 57, "{log:?}");
    }

    /// **The #1725 re-check's second case.** A question the bus does not
    /// answer (its deadline missed with the connection alive, so no second
    /// marker follows) says nothing about `NetworkManager`, so since #1710
    /// the takeover watch asks again at its next read on a timer, here the
    /// idle re-read a minute after the read that followed it, which finds
    /// `NetworkManager` gone:
    ///
    /// - a hole's question at 30 s: asked again at 90 s, taken at 100 s;
    /// - the question the watch asks when it starts: asked again at 60 s,
    ///   taken at 70 s.
    ///
    /// Until #1710 the unanswered question read as `NetworkManager` holding
    /// its name and, with the rule in, nothing asked again, so its loss was
    /// not seen for the session (the re-check: not taken in ten minutes).
    ///
    /// **Falsification:** forget that the bus did not answer (ask on a timer
    /// only while the rule is out) and neither case ends.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_question_is_asked_again_at_the_next_read_on_a_timer() {
        for (case, answers, items, log_want, taken_at) in [
            (
                "at a hole",
                vec![Ok(true), Err(timed_out()), Ok(false)],
                vec![(30, SignalItem::Resubscribed)],
                vec![
                    "marker",
                    "nm has owner",
                    "read",
                    "nm has owner",
                    "read",
                    "read",
                ],
                100,
            ),
            (
                "when the watch starts",
                vec![Err(timed_out()), Ok(false)],
                Vec::new(),
                vec!["nm has owner", "read", "read"],
                70,
            ),
        ] {
            let started = tokio::time::Instant::now();
            let (taken, log) = drive_takeover_ruled(
                RuleIn::Now,
                LinkBackend::NetworkManager,
                answers,
                at_seconds(items),
                (0..10).map(|_| Ok(idle())).collect(),
                NETWORKD_IDLE_RECHECK * 10,
            )
            .await;
            let mut want = vec!["subscribe", "rule installed", "read", "nm has owner"];
            want.extend(log_want);
            assert_eq!(log, want, "{case}");
            assert_eq!(
                taken.map(|links| (links, started.elapsed())),
                Some((names(&idle()), Duration::from_secs(taken_at))),
                "{case}: {log:?}"
            );
        }
    }

    /// A question finds a `NetworkManager` back whose owner change reached
    /// nobody, wherever the takeover watch was (#1710; the #1725 re-check's
    /// NIT). In each case `NetworkManager` is lost at 30 s, the watch sees
    /// that, and it comes back inside a hole, beside an idle networkd:
    ///
    /// - inside its grace period (a hole at 35 s): the hole asks, finds an
    ///   owner, and the grace period ends there, so nothing is read at
    ///   40 s;
    /// - after it, with networkd not running when the grace period ended
    ///   (a hole at 50 s): the hole asks, finds an owner, and networkd's
    ///   reading is judged by the `NetworkManager` rule again.
    ///
    /// Until #1710 a hole asked only while the watch took `NetworkManager`
    /// to hold its name, so in both cases the idle networkd took the list
    /// from a `NetworkManager` that was back (at 40 s and at 50 s), and the
    /// stop watch's first read handed it back: one bounce. The same for a
    /// hole while the read at the end of the grace period is in flight is
    /// `a_hole_while_networkd_is_read_for_a_networkmanager_gone_asks_first`.
    ///
    /// **Falsification:** ask only while the watch takes `NetworkManager` to
    /// hold its name (the `nm == NmName::Held` guard before #1710), or read
    /// an owner as nothing new from `NmName::Lost` or `NmName::Gone`, and
    /// both cases take the list.
    #[tokio::test(start_paused = true)]
    async fn a_question_finds_a_networkmanager_back_that_no_owner_change_reached() {
        for (case, hole_at, reads, log_want) in [
            (
                "inside its grace period",
                35,
                vec![Ok(idle()), Ok(idle())],
                vec![
                    "org.freedesktop.NetworkManager lost",
                    "marker",
                    "nm has owner",
                    "read",
                ],
            ),
            (
                "after it",
                50,
                vec![Ok(idle()), not_running(), Ok(idle())],
                vec![
                    "org.freedesktop.NetworkManager lost",
                    "read",
                    "marker",
                    "nm has owner",
                    "read",
                ],
            ),
        ] {
            let (taken, log) = drive_takeover_ruled(
                RuleIn::Now,
                LinkBackend::NetworkManager,
                vec![Ok(true), Ok(true)],
                at_seconds(vec![sign(30, NM_LOST), (hole_at, SignalItem::Resubscribed)]),
                reads,
                // Short of the idle re-read a minute after the hole's read.
                Duration::from_secs(90),
            )
            .await;
            assert_eq!(taken, None, "{case}: {log:?}");
            let mut want = vec!["subscribe", "rule installed", "read", "nm has owner"];
            want.extend(log_want);
            assert_eq!(log, want, "{case}");
        }
    }

    /// `NetworkManager` lost at 30 s has stayed away for the grace period, so
    /// networkd is read at 40 s by the rule from no source, raced with the
    /// subscription ([`read_beside_nm`]). A hole at 40.5 s, while that read
    /// is in flight, drops it, and the read that replaces it asks first
    /// whether `NetworkManager` is back (#1710): it is, so the idle networkd
    /// is judged by the `NetworkManager` rule and does not take the list.
    /// Until #1710 the hole re-read at once without asking, by the rule from
    /// no source, and the list went to networkd at 40.5 s and came back on
    /// the stop watch's first read.
    ///
    /// **Falsification:** read again inside `read_beside_nm` on a hole, as
    /// before #1710, and the list is taken at 40.5 s.
    #[tokio::test(start_paused = true)]
    async fn a_hole_while_networkd_is_read_for_a_networkmanager_gone_asks_first() {
        let (taken, made) = drive_takeover_timed(
            vec![
                (30_000, sign(0, NM_LOST).1),
                (40_500, SignalItem::Resubscribed),
            ],
            vec![
                (Duration::ZERO, Ok(idle())),
                (Duration::from_secs(1), Ok(idle())),
                (Duration::ZERO, Ok(idle())),
            ],
            NETWORKD_STOP_GRACE * 9,
        )
        .await;
        assert_eq!(
            taken, None,
            "an idle networkd took the list from a NetworkManager back inside the hole"
        );
        assert_eq!(made, [0, 40_000, 40_500]);
    }

    // --- the #1738 review ---

    /// The stop watch's steps up to `NmAbsent` on a rule lost at 30 s for
    /// good: the timer's question at 40 s finds networkd gone, the one at the
    /// end of its grace period (50 s) finds it still away, and
    /// `NetworkManager` is not running when it is read then.
    fn to_nm_absent_without_the_rule() -> Vec<&'static str> {
        vec![
            "subscribe",
            "rule installed @0s",
            "first read of networkd @0s",
            "rule out @30s",
            "has owner @40s",
            "has owner @50s",
            "read nm @50s",
        ]
    }

    /// **The review's R1 (LOW-1).** The stop watch's rule is lost at 30 s
    /// for good, networkd stops, and `NetworkManager` is not running when the
    /// watch reads it at the end of the grace period, so the watch is in
    /// `NmAbsent`. networkd then comes back managing nothing, unseen, beside
    /// a `NetworkManager` that has started, and `listen`'s poll says so at
    /// 95 s. The verdict moves the watch as it moves `Running`: it asks about
    /// `NetworkManager`, checks networkd, and hands the list over at 95 s.
    /// Main (`794c38bb`), where the lost rule still read as in and the watch
    /// never left `Running`, hands it over at the same verdict. Under #1710
    /// as first built `NmAbsent` followed nothing while the rule was out, and
    /// the list stayed on networkd's last links for the ten minutes. The
    /// verdict is at 95 s, not on one of the timer's questions (60 s, 70 s
    /// and so on), so which of the two comes first is not a scheduling
    /// question.
    ///
    /// **Falsification:** give `NmAbsent` no verdict arm without the rule
    /// and the 100 s question finds nothing new the script says, so the
    /// watch does not end; drop its rule-out arm and it does not end either.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_the_polls_verdict_still_moves_a_stop_watch_with_neither_daemon() {
        let script = StopScript {
            rule: RuleIn::Script(&[(0, true), (30, false)]),
            items: Vec::new(),
            start: Ok(managing()),
            owner: (0..6).map(|_| Ok(false)).collect(),
            verdicts: vec![(95, Manages::No)],
            nm_owner: vec![Ok(false), Ok(false), Ok(false), Ok(false), Ok(true)],
            networkd: Some(vec![Ok(idle())]),
            nm: vec![nm_not_running(), nm_links()],
        };
        let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
        assert_eq!(
            ended,
            Some((
                Handover::ManagesNothing,
                vec!["nm0".to_owned()],
                Duration::from_secs(95)
            )),
            "{log:?}"
        );
        let mut want: Vec<String> = to_nm_absent_without_the_rule()
            .into_iter()
            .map(String::from)
            .collect();
        for at in [60, 70, 80, 90] {
            want.push(format!("has owner @{at}s"));
            want.push(format!("nm has owner @{at}s"));
        }
        want.extend(
            [
                "verdict No @95s",
                "nm has owner @95s",
                "read networkd @95s",
                "read nm @95s",
            ]
            .map(String::from),
        );
        assert_eq!(log, want);
    }

    /// Without its rule, a stop watch with neither daemon running asks the
    /// bus every [`NETWORKD_RECHECK`] for networkd's owner, then for
    /// `NetworkManager`'s, and reads the one that is back, as their owner
    /// changes would (the review's LOW-1; `ask_whether_back`):
    ///
    /// - networkd back managing nothing, with no verdict yet (70 s): read,
    ///   and `NetworkManager`, which answers, takes the list;
    /// - `NetworkManager` started while networkd stays away (70 s): read,
    ///   and it takes the list;
    /// - a question about networkd the bus does not answer (60 s) says
    ///   nothing, so `NetworkManager` is not asked about on that tick, and
    ///   the next one (70 s) asks both again;
    /// - the rule lost (55 s) while the watch is already there, after a loss
    ///   it saw at 30 s: the loss ends the wait, and the timer's question at
    ///   65 s finds `NetworkManager` running.
    ///
    /// **Falsification:** drop `NmAbsent`'s rule-out arm and none of the
    /// four ends; ask only for networkd's owner and the last three do not;
    /// go on to `NetworkManager`'s question after an unanswered one about
    /// networkd and the third ends at 60 s; pass the rule going over at
    /// `NmAbsent` (`takes_rule_out` `Running` alone) and the fourth does not.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_a_stop_watch_with_neither_daemon_asks_for_both_on_a_timer() {
        for (case, rule, items, owner, nm_owner, ended_want, log_want) in [
            (
                "networkd back",
                RuleIn::Script(&[(0, true), (30, false)]),
                Vec::new(),
                vec![Ok(false), Ok(false), Ok(false), Ok(true)],
                vec![Ok(false)],
                (Handover::ManagesNothing, 70),
                [
                    to_nm_absent_without_the_rule(),
                    vec![
                        "has owner @60s",
                        "nm has owner @60s",
                        "has owner @70s",
                        "read networkd @70s",
                        "read nm @70s",
                    ],
                ]
                .concat(),
            ),
            (
                "NetworkManager started",
                RuleIn::Script(&[(0, true), (30, false)]),
                Vec::new(),
                vec![Ok(false), Ok(false), Ok(false), Ok(false)],
                vec![Ok(false), Ok(true)],
                (Handover::Stopped, 70),
                [
                    to_nm_absent_without_the_rule(),
                    vec![
                        "has owner @60s",
                        "nm has owner @60s",
                        "has owner @70s",
                        "nm has owner @70s",
                        "read nm @70s",
                    ],
                ]
                .concat(),
            ),
            (
                "networkd's question unanswered",
                RuleIn::Script(&[(0, true), (30, false)]),
                Vec::new(),
                vec![Ok(false), Ok(false), Err(timed_out()), Ok(false)],
                vec![Ok(true)],
                (Handover::Stopped, 70),
                [
                    to_nm_absent_without_the_rule(),
                    vec![
                        "has owner @60s",
                        "has owner @70s",
                        "nm has owner @70s",
                        "read nm @70s",
                    ],
                ]
                .concat(),
            ),
            (
                "the rule lost there",
                RuleIn::Script(&[(0, true), (55, false)]),
                vec![sign(30, LOST)],
                vec![Ok(false)],
                vec![Ok(true)],
                (Handover::Stopped, 65),
                vec![
                    "subscribe",
                    "rule installed @0s",
                    "first read of networkd @0s",
                    "org.freedesktop.network1 lost",
                    "read nm @40s",
                    "rule out @55s",
                    "has owner @65s",
                    "nm has owner @65s",
                    "read nm @65s",
                ],
            ),
        ] {
            let script = StopScript {
                rule,
                items,
                start: Ok(managing()),
                owner,
                verdicts: Vec::new(),
                nm_owner,
                networkd: Some(vec![Ok(idle())]),
                nm: vec![nm_not_running(), nm_links()],
            };
            let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
            let (handover, at) = ended_want;
            assert_eq!(
                ended,
                Some((handover, vec!["nm0".to_owned()], Duration::from_secs(at))),
                "{case}: {log:?}"
            );
            assert_eq!(log, log_want, "{case}");
        }
    }

    /// Neither daemon running and the rule out for good costs the stop watch
    /// two questions every 10 s, and nothing more: ten minutes of it, the
    /// loss seen once, networkd's owner asked at 40 s, 50 s and then with
    /// `NetworkManager`'s at 60 s to 600 s, and nothing read after the read of
    /// `NetworkManager` at 50 s.
    ///
    /// **Falsification:** re-arm the wait for the rule to go at `NmAbsent`
    /// while it is out and [`RULE_OUT_LIMIT`] fails the test; ask on every
    /// pass with no timer and the owner script runs out.
    #[tokio::test(start_paused = true)]
    async fn a_stop_watch_with_neither_daemon_and_no_rule_does_not_spin() {
        let script = StopScript {
            rule: RuleIn::Script(&[(0, true), (30, false)]),
            items: Vec::new(),
            start: Ok(managing()),
            owner: (0..57).map(|_| Ok(false)).collect(),
            verdicts: Vec::new(),
            nm_owner: Vec::new(),
            networkd: Some(Vec::new()),
            nm: vec![nm_not_running()],
        };
        let (ended, log) = drive_fallback_beside(script, Duration::from_secs(605)).await;
        assert_eq!(ended, None, "{log:?}");
        assert_eq!(count_of(&log, "rule out"), 1, "{log:?}");
        assert_eq!(count_of(&log, "has owner"), 57, "{log:?}");
        assert_eq!(count_of(&log, "nm has owner"), 55, "{log:?}");
        assert_eq!(log.len(), 3 + 1 + 57 + 55 + 1, "{log:?}");
    }

    /// **The review's R3 (LOW-2), and its sibling.** Without the rule,
    /// networkd coming back reaches the stop watch no more than its loss
    /// does, so before it reads `NetworkManager` on a timer, the watch asks
    /// whether networkd has its name back, and reads networkd if it has:
    ///
    /// - at the end of a grace period (50 s), started by a question at 40 s
    ///   that caught a networkd restart in its gap;
    /// - at the end of the wait after a `NetworkManager` that failed to
    ///   answer (60 s), with networkd back meanwhile.
    ///
    /// networkd manages a link, so it is the source again. Under #1710 as
    /// first built the watch read `NetworkManager` instead, which took the
    /// list (at 50 s and 60 s), for the takeover watch's first read to hand
    /// it back: one bounce per question that lands in a restart gap.
    ///
    /// **Falsification:** read `NetworkManager` at the end of the wait
    /// without asking and both cases read it and end; ask only at the end
    /// of a grace period and the second does.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_the_stop_watch_asks_for_networkd_before_reading_networkmanager() {
        let failed = || (Duration::ZERO, Err(timed_out()));
        for (case, owner, nm, budget, log_tail) in [
            (
                "the end of the grace period",
                vec![Ok(false), Ok(true)],
                vec![nm_links()],
                55,
                vec!["has owner @40s", "has owner @50s", "read networkd @50s"],
            ),
            (
                "the re-read of a NetworkManager that failed",
                vec![Ok(false), Ok(false), Ok(true)],
                vec![failed(), nm_links()],
                65,
                vec![
                    "has owner @40s",
                    "has owner @50s",
                    "read nm @50s",
                    "has owner @60s",
                    "read networkd @60s",
                ],
            ),
        ] {
            let (ended, log) = drive_fallback_ruled(
                RuleIn::Script(&[(0, true), (30, false)]),
                Vec::new(),
                owner,
                nm,
                Duration::from_secs(budget),
            )
            .await;
            assert_eq!(ended, None, "{case}: {log:?}");
            let mut want = vec![
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "rule out @30s",
            ];
            want.extend(log_tail);
            assert_eq!(log, want, "{case}");
        }
    }

    /// **The review's R2 (LOW-2), the takeover watch's half.** From
    /// `NetworkManager` beside an idle networkd, the rule is lost at 30 s
    /// for good. The question at 40 s lands in a `NetworkManager` restart
    /// gap and finds no owner, which starts the grace period, and
    /// `NetworkManager` is back at once, unseen. At the end of the grace
    /// period (50 s) the watch asks again before it reads, finds it back, and
    /// the idle networkd is judged by the `NetworkManager` rule. Under #1710
    /// as first built nothing asked there, so networkd took the list at 50 s
    /// by the rule from no source, and the stop watch's first read handed it
    /// back.
    ///
    /// **Falsification:** ask at the end of a grace period only after an
    /// unanswered question (`!owner_rule.is_installed()` dropped for
    /// `Woken::NmGone`) and the list is taken at 50 s.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_the_takeover_watch_asks_again_at_the_end_of_the_grace_period() {
        let (taken, log) = drive_takeover_ruled(
            RuleIn::Script(&[(0, true), (30, false)]),
            LinkBackend::NetworkManager,
            vec![Ok(true), Ok(false)],
            futures_util::stream::empty(),
            (0..10).map(|_| Ok(idle())).collect(),
            Duration::from_secs(55),
        )
        .await;
        assert_eq!(taken, None, "{log:?}");
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "read",
                "nm has owner",
                "rule out @30s",
                "nm has owner",
                "nm has owner",
                "read",
            ]
        );
    }

    /// Without its rule, a reading with a timer of its own keeps it (the
    /// review's LOW-3). From `NetworkManager`, beside a networkd whose links
    /// stay undecided (a systemd older than 249, whose every `Describe`
    /// fails and says so at `warn!` per link), with the rule lost at 5 s:
    /// networkd is read on its back-off, at 10 s, 20 s and 30 s and then a
    /// minute apart (90 s, 150 s), as with the rule, and `NetworkManager` is
    /// asked about every 10 s on the question's own timer. Under #1710 as
    /// first built every reading was read every 10 s while the rule was out,
    /// 16 reads here, which for a real networkd is a `ListLinks` and a
    /// `Describe` and a `Get` per link each time, and on such a systemd a
    /// `warn!` per link every 10 s.
    ///
    /// **Falsification:** cap every reading's timer at 10 s while the rule
    /// is out (#1710 as first built) and networkd is read 16 times.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_an_undecided_networkd_is_read_on_its_own_back_off() {
        let (taken, log) = drive_takeover_ruled(
            RuleIn::Script(&[(0, true), (5, false)]),
            LinkBackend::NetworkManager,
            Vec::new(),
            futures_util::stream::empty(),
            (0..20).map(|_| Ok(undecided())).collect(),
            Duration::from_secs(155),
        )
        .await;
        assert_eq!(taken, None, "{log:?}");
        assert_eq!(count_of(&log, "read"), 6, "{log:?}");
        assert_eq!(count_of(&log, "nm has owner"), 1 + 15, "{log:?}");
        assert_eq!(count_of(&log, "rule out"), 1, "{log:?}");
    }

    /// **The review's R4 (NIT-1), and its sibling.** After a question the bus
    /// left unanswered, every read of networkd asks first, whatever woke the
    /// takeover watch. In both cases `NetworkManager` is lost at 30 s, seen,
    /// and back inside a hole whose question the bus does not answer, beside
    /// an idle networkd:
    ///
    /// - after its grace period, with networkd not running when it ended: a
    ///   hole at 50 s asks, unanswered, and networkd starting at 60 s asks
    ///   before it is read;
    /// - inside its grace period: a hole at 35 s asks, unanswered, and the
    ///   end of the grace period (40 s) asks before it reads.
    ///
    /// Either question finds `NetworkManager` back, so the idle networkd is
    /// judged by the `NetworkManager` rule and the list stays. Until the
    /// review neither asked, so networkd took the list by the rule from no
    /// source (at 60 s and 40 s), for the stop watch's first read to hand it
    /// back.
    ///
    /// **Falsification:** ask after an unanswered question only at a read
    /// on a timer (#1710 as first built) and both cases take the list.
    #[tokio::test(start_paused = true)]
    async fn after_an_unanswered_question_every_read_asks_first() {
        for (case, items, reads, budget, log_tail) in [
            (
                "at networkd's own owner change",
                vec![
                    sign(30, NM_LOST),
                    (50, SignalItem::Resubscribed),
                    sign(60, BACK),
                ],
                vec![Ok(idle()), not_running(), not_running(), Ok(idle())],
                100,
                vec![
                    "org.freedesktop.NetworkManager lost",
                    "read",
                    "marker",
                    "nm has owner",
                    "read",
                    "org.freedesktop.network1 owned",
                    "nm has owner",
                    "read",
                ],
            ),
            (
                "at the end of the grace period",
                vec![sign(30, NM_LOST), (35, SignalItem::Resubscribed)],
                vec![Ok(idle()), Ok(idle()), Ok(idle())],
                50,
                vec![
                    "org.freedesktop.NetworkManager lost",
                    "marker",
                    "nm has owner",
                    "read",
                    "nm has owner",
                    "read",
                ],
            ),
        ] {
            let (taken, log) = drive_takeover_ruled(
                RuleIn::Now,
                LinkBackend::NetworkManager,
                vec![Ok(true), Err(timed_out())],
                at_seconds(items),
                reads,
                Duration::from_secs(budget),
            )
            .await;
            assert_eq!(taken, None, "{case}: {log:?}");
            let mut want = vec!["subscribe", "rule installed", "read", "nm has owner"];
            want.extend(log_tail);
            assert_eq!(log, want, "{case}");
        }
    }

    /// The rule going while the read at the end of `NetworkManager`'s grace
    /// period is in flight changes nothing there (the review's NIT-4, its
    /// mutation X04): the read goes on and its answer is judged, by the rule
    /// from no source, at 42 s. Nothing in what the read answers is stale
    /// for it, and the next wait picks its timers.
    ///
    /// **Falsification:** drop the in-flight read on the rule going, as on a
    /// hole (`read_beside_nm` returning `Woken::Hole` for it), and the watch
    /// asks, finds `NetworkManager` back, reads again at 41 s and keeps the
    /// list.
    #[tokio::test(start_paused = true)]
    async fn the_rule_going_does_not_drop_the_read_at_the_end_of_the_grace_period() {
        let (taken, made) = drive_takeover_timed_ruled(
            RuleIn::Script(&[(0, true), (41, false)]),
            vec![(30_000, sign(0, NM_LOST).1)],
            vec![
                (Duration::ZERO, Ok(idle())),
                (Duration::from_secs(2), Ok(idle())),
                (Duration::ZERO, Ok(idle())),
            ],
            NETWORKD_STOP_GRACE * 9,
        )
        .await;
        assert_eq!(
            taken,
            Some((names(&idle()), Duration::from_secs(42))),
            "{made:?}"
        );
        assert_eq!(made, [0, 40_000]);
    }

    /// The rule going while the stop watch reads `NetworkManager` is no sign
    /// to that step (the review's NIT-4, its mutation X05): the read, made at
    /// 40 s after a loss the watch saw and answering at 45 s, goes on, and
    /// is not sent again at 42 s.
    ///
    /// **Falsification:** make the rule going a sign to every step
    /// (`next_sign` handing it on whatever `takes_rule_out` says) and the
    /// read is sent again at 42 s, and the watch ends there.
    #[tokio::test(start_paused = true)]
    async fn the_rule_going_does_not_resend_a_read_in_flight() {
        let (ended, log) = drive_fallback_ruled(
            RuleIn::Script(&[(0, true), (42, false)]),
            vec![sign(30, LOST)],
            Vec::new(),
            vec![
                (Duration::from_secs(5), Ok(vec!["nm0".to_owned()])),
                nm_links(),
            ],
            NETWORKD_IDLE_RECHECK,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(45))),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
                "read nm @40s",
                "rule out @42s",
            ]
        );
    }

    /// A sign that is ready when the rule goes is still taken, in the wait
    /// without the rule (the review's NIT-4, its mutation X15): `with_rule`
    /// sees the loss first, at 30 s, and then networkd's loss, queued at the
    /// same moment, which starts the grace period there. At its end the
    /// watch asks once whether networkd is back (LOW-2), and reads
    /// `NetworkManager` at 40 s.
    ///
    /// **Falsification:** wait for the rule's return alone while it is out
    /// (no sign arm in `with_rule`'s wait without the rule) and the loss is
    /// not seen: the watch asks on its timer instead, past the script.
    #[tokio::test(start_paused = true)]
    async fn a_sign_ready_when_the_rule_goes_is_still_taken() {
        let (ended, log) = drive_fallback_ruled(
            RuleIn::Script(&[(0, true), (30, false)]),
            vec![sign(30, LOST)],
            vec![Ok(false)],
            vec![nm_links()],
            NETWORKD_IDLE_RECHECK,
        )
        .await;
        assert_eq!(
            ended,
            Some((vec!["nm0".to_owned()], Duration::from_secs(40))),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "rule out @30s",
                "org.freedesktop.network1 lost",
                "has owner @40s",
                "read nm @40s",
            ]
        );
    }

    // --- the #1738 re-check (#1739) ---

    /// **The #1738 re-check's R5 to R7 (#1739, item 1).** The stop watch's
    /// rule is lost at 30 s for good, and networkd comes back managing no
    /// link beside a running `NetworkManager`, which `listen`'s poll says.
    /// Each case is at a step that only a question on the timer leads to
    /// while the rule is out, and the verdict moves it as it moves `Running`:
    /// the watch asks about `NetworkManager`, checks networkd, and hands the
    /// list over at the verdict.
    ///
    /// - The grace period (`Stopped`): the question at 40 s catches networkd
    ///   in a restart gap, and the verdict comes at 41 s.
    /// - `Unsure`: the question at 40 s goes unanswered, and the verdict
    ///   comes at 41 s.
    /// - The wait after a failed read (`NmFailed`): networkd is gone at 40 s
    ///   and still away at the end of its grace period (50 s),
    ///   `NetworkManager` fails the read there, and the verdict comes at
    ///   52 s.
    ///
    /// `main` before #1738 (`794c38bb`), where the lost rule still read as
    /// in and the watch never left `Running`, hands over at the same
    /// verdicts, with the same four entries after them. #1738 took no verdict
    /// at these steps without the rule, and handed over at their timers: at
    /// 50 s, 50 s and 60 s.
    ///
    /// **Falsification:** take no verdict at one of the three steps without
    /// the rule (`sign_or_verdict` waiting for a sign alone there) and that
    /// case hands over at its timer instead.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_the_polls_verdict_moves_each_step_a_question_leads_to() {
        for (case, owner, verdict_at, nm, before_it) in [
            (
                "the grace period",
                vec![Ok(false), Ok(true)],
                41,
                vec![nm_links()],
                vec!["has owner @40s"],
            ),
            (
                "an unanswered question",
                vec![Err(timed_out()), Ok(true)],
                41,
                vec![nm_links()],
                vec!["has owner @40s"],
            ),
            (
                "the wait after a failed read",
                vec![Ok(false), Ok(false), Ok(true)],
                52,
                vec![(Duration::ZERO, Err(timed_out())), nm_links()],
                vec!["has owner @40s", "has owner @50s", "read nm @50s"],
            ),
        ] {
            let script = StopScript {
                rule: RuleIn::Script(&[(0, true), (30, false)]),
                items: Vec::new(),
                start: Ok(managing()),
                owner,
                verdicts: vec![(verdict_at, Manages::No)],
                nm_owner: vec![Ok(true)],
                networkd: Some(vec![Ok(idle())]),
                nm,
            };
            let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
            assert_eq!(
                ended,
                Some((
                    Handover::ManagesNothing,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(verdict_at)
                )),
                "{case}: {log:?}"
            );
            let mut want: Vec<String> = [
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "rule out @30s",
            ]
            .into_iter()
            .chain(before_it)
            .map(String::from)
            .collect();
            want.extend([
                format!("verdict No @{verdict_at}s"),
                format!("nm has owner @{verdict_at}s"),
                format!("read networkd @{verdict_at}s"),
                format!("read nm @{verdict_at}s"),
            ]);
            assert_eq!(log, want, "{case}");
        }
    }

    /// **A verdict sent before the step began is stale (#1740 review,
    /// LOW-1).** The rule is lost at 30 s for good. The question at 40 s
    /// finds networkd gone, at 50 s it is back but undecided (so the watch
    /// re-checks it), and the poll says `No` at 53 s, during a re-check that
    /// does not watch the verdict. The re-read at 60 s finds networkd gone
    /// again, `NetworkManager` has no owner at that moment and has started
    /// by 70 s. That verdict was sent before the read that found networkd
    /// gone, so it says nothing about it: the grace period that begins at
    /// 60 s ignores it and is read at its end, 70 s, as before #1739. Taken
    /// at once, it asked about `NetworkManager`, went on to `Running` and
    /// handed the list over at 80 s.
    ///
    /// **Falsification:** do not mark the verdict seen on a step into
    /// `Stopped` and the list is handed over at 80 s, after two more
    /// questions.
    #[tokio::test(start_paused = true)]
    async fn a_verdict_sent_before_the_grace_period_began_does_not_end_it() {
        let script = StopScript {
            rule: RuleIn::Script(&[(0, true), (30, false)]),
            items: Vec::new(),
            start: Ok(managing()),
            owner: vec![Ok(false), Ok(true), Ok(false), Ok(false), Ok(false)],
            verdicts: vec![(53, Manages::No)],
            nm_owner: vec![Ok(false)],
            networkd: Some(vec![Ok(undecided()), not_running()]),
            nm: vec![nm_links()],
        };
        let (ended, log) = drive_fallback_beside(script, Duration::from_secs(120)).await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(70)
            )),
            "{log:?}"
        );
        assert_eq!(
            log,
            [
                "subscribe",
                "rule installed @0s",
                "first read of networkd @0s",
                "rule out @30s",
                "has owner @40s",
                "has owner @50s",
                "read networkd @50s",
                "verdict No @53s",
                "read networkd @60s",
                "has owner @70s",
                "read nm @70s",
            ]
        );
    }

    /// With the rule in, the grace period and the wait after a failed read
    /// of `NetworkManager` take no verdict, as before #1739 (its healthy-bus
    /// half): a networkd that comes back there is its owner change, so a
    /// verdict sent during the grace period (35 s), or during the wait
    /// after a read that failed at 40 s (45 s), stays unseen, and the step
    /// ends on its timer, reading `NetworkManager` at 40 s or at 50 s, which
    /// takes the list. Nothing is asked. The records are those of `main`
    /// before #1739 (`ec05911b`), entry for entry. (`Unsure` is reached only
    /// from a question on the timer, which only a watch without its rule
    /// asks.)
    ///
    /// **Falsification:** take the verdict at those steps whatever the rule
    /// (`sign_or_verdict` without its `is_installed` test) and the verdict
    /// asks about `NetworkManager` at 35 s or 45 s, which has no owner, so
    /// networkd is the source again and neither case ends.
    #[tokio::test(start_paused = true)]
    async fn with_its_rule_a_verdict_inside_a_step_on_a_timer_waits_for_its_end() {
        for (case, verdict_at, nm, ends_at, after_the_loss) in [
            (
                "the grace period",
                35,
                vec![nm_links()],
                40,
                vec!["verdict No @35s", "read nm @40s"],
            ),
            (
                "the wait after a failed read",
                45,
                vec![(Duration::ZERO, Err(timed_out())), nm_links()],
                50,
                vec!["read nm @40s", "verdict No @45s", "read nm @50s"],
            ),
        ] {
            let script = StopScript {
                rule: RuleIn::Now,
                items: vec![sign(30, LOST)],
                start: Ok(managing()),
                owner: Vec::new(),
                verdicts: vec![(verdict_at, Manages::No)],
                nm_owner: Vec::new(),
                networkd: Some(Vec::new()),
                nm,
            };
            let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
            assert_eq!(
                ended,
                Some((
                    Handover::Stopped,
                    vec!["nm0".to_owned()],
                    Duration::from_secs(ends_at)
                )),
                "{case}: {log:?}"
            );
            let mut want = vec![
                "subscribe",
                "rule installed",
                "first read of networkd @0s",
                "org.freedesktop.network1 lost",
            ];
            want.extend(after_the_loss);
            assert_eq!(log, want, "{case}");
        }
    }

    /// Without its rule, a verdict beside a `NetworkManager` that has no
    /// owner makes networkd the source again, unread
    /// (`Fallback::after_the_verdict`): the poll sends one only on a reading
    /// networkd answered, so networkd is back, and there is nothing to hand
    /// the list to. From then on the watch is `Running` on its timer, whose
    /// question finds networkd's owner and, beside a networkd the poll found
    /// managing nothing, goes on to `NetworkManager`'s (10 s on). In both
    /// cases the rule is lost at 30 s for good, and the question at 40 s
    /// finds networkd gone:
    ///
    /// - with neither daemon running (`NmAbsent`, from 50 s), the verdict at
    ///   55 s (the #1738 re-check's Y05, #1739);
    /// - inside the grace period (`Stopped`), the verdict at 45 s (#1739).
    ///
    /// **Falsification:** leave the watch at `NmAbsent` on such a verdict
    /// and the first case's question at 65 s finds networkd back and reads
    /// it; take no verdict in the grace period without the rule and the
    /// second's question at 50 s does.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_a_verdict_beside_no_networkmanager_makes_networkd_the_source() {
        let not_at_nm_absent = [
            "subscribe",
            "rule installed @0s",
            "first read of networkd @0s",
            "rule out @30s",
            "has owner @40s",
        ];
        for (case, owner, verdict_at, budget, log_want) in [
            (
                "neither daemon",
                vec![Ok(false), Ok(false), Ok(true)],
                55,
                70,
                [
                    to_nm_absent_without_the_rule(),
                    vec![
                        "verdict No @55s",
                        "nm has owner @55s",
                        "has owner @65s",
                        "nm has owner @65s",
                    ],
                ]
                .concat(),
            ),
            (
                "the grace period",
                vec![Ok(false), Ok(true)],
                45,
                58,
                [
                    not_at_nm_absent.to_vec(),
                    vec![
                        "verdict No @45s",
                        "nm has owner @45s",
                        "has owner @55s",
                        "nm has owner @55s",
                    ],
                ]
                .concat(),
            ),
        ] {
            let script = StopScript {
                rule: RuleIn::Script(&[(0, true), (30, false)]),
                items: Vec::new(),
                start: Ok(managing()),
                owner,
                verdicts: vec![(verdict_at, Manages::No)],
                nm_owner: Vec::new(),
                networkd: Some(vec![Ok(idle())]),
                nm: vec![nm_not_running(), nm_not_running()],
            };
            let (ended, log) = drive_fallback_beside(script, Duration::from_secs(budget)).await;
            assert_eq!(ended, None, "{case}: {log:?}");
            assert_eq!(log, log_want, "{case}");
        }
    }

    /// Without its rule, a question about `NetworkManager` that the bus
    /// leaves unanswered says nothing, and is not taken as an owner
    /// (`ask_whether_back`; the #1738 re-check's Y07, #1739): with neither
    /// daemon running, the tick at 60 s finds networkd away and gets no
    /// answer about `NetworkManager`, so `NetworkManager` is not read then.
    /// The tick at 70 s asks both again, finds `NetworkManager` running, and
    /// reads it, and it takes the list.
    ///
    /// **Falsification:** take an unanswered question about
    /// `NetworkManager` as an owner and the watch reads it at 60 s, and
    /// ends there.
    #[tokio::test(start_paused = true)]
    async fn without_its_rule_an_unanswered_question_about_networkmanager_is_no_owner() {
        let script = StopScript {
            rule: RuleIn::Script(&[(0, true), (30, false)]),
            items: Vec::new(),
            start: Ok(managing()),
            owner: vec![Ok(false), Ok(false), Ok(false), Ok(false)],
            verdicts: Vec::new(),
            nm_owner: vec![Err(timed_out()), Ok(true)],
            networkd: Some(Vec::new()),
            nm: vec![nm_not_running(), nm_links()],
        };
        let (ended, log) = drive_fallback_beside(script, NETWORKD_IDLE_RECHECK * 10).await;
        assert_eq!(
            ended,
            Some((
                Handover::Stopped,
                vec!["nm0".to_owned()],
                Duration::from_secs(70)
            )),
            "{log:?}"
        );
        let mut want = to_nm_absent_without_the_rule();
        want.extend([
            "has owner @60s",
            "nm has owner @60s",
            "has owner @70s",
            "nm has owner @70s",
            "read nm @70s",
        ]);
        assert_eq!(log, want);
    }

    /// What one of the takeover watch's lines about `NetworkManager`'s name
    /// says ([`say_nm_step`]), as a short tag; any other line as it is.
    fn nm_step_said(message: String) -> String {
        [
            ("has no bus name", "lost"),
            (
                "is back within the grace period",
                "back within the grace period",
            ),
            ("has stayed without its bus name", "gone"),
            ("NetworkManager is back;", "back"),
        ]
        .into_iter()
        .find(|(says, _)| message.contains(says))
        .map_or(message, |(_, tag)| tag.to_owned())
    }

    /// The takeover watch says `NetworkManager` gone only once the question
    /// at the end of its grace period, if one is asked there, has found no
    /// owner (#1739, item 2; the #1738 re-check's NIT-A). From
    /// `NetworkManager` beside an idle networkd, `NetworkManager` loses its
    /// name and its grace period runs:
    ///
    /// - without the rule (lost at 30 s for good), the question at 40 s
    ///   lands in a restart gap and the one at 50 s finds it back: it is said
    ///   back within the grace period, and the list stays;
    /// - with the rule, its loss seen at 30 s and its return unseen inside a
    ///   hole at 35 s whose question the bus leaves unanswered: the question
    ///   at 40 s finds it back, and the same is said;
    /// - without the rule and still away at 50 s: it is said gone after that
    ///   question, and networkd takes the list;
    /// - with the rule, gone for good from 30 s: nothing asks, and it is said
    ///   gone at 40 s, as before #1739.
    ///
    /// The calls are the same in every case as before #1739. Until then the
    /// first two said it gone at the end of the grace period, and back a
    /// line later.
    ///
    /// **Falsification:** step to `Gone`, and say it, as the grace period
    /// runs out, before the read's question (#1738), and the first two cases
    /// say it gone and then back.
    #[tokio::test(start_paused = true)]
    async fn networkmanager_is_said_gone_only_once_the_question_has_found_no_owner() {
        let rule_out = RuleIn::Script(&[(0, true), (30, false)]);
        let asked_without_the_rule = vec![
            "subscribe",
            "rule installed @0s",
            "read",
            "nm has owner",
            "rule out @30s",
            "nm has owner",
            "nm has owner",
            "read",
        ];
        let with_the_rule = ["subscribe", "rule installed", "read", "nm has owner"];
        let nm_lost = "org.freedesktop.NetworkManager lost";
        let taken = Some(names(&idle()));
        for (case, rule, nm, items, budget, taken_want, log_want, said_want) in [
            (
                "back, without the rule",
                rule_out,
                vec![Ok(true), Ok(false), Ok(true)],
                Vec::new(),
                55,
                None,
                asked_without_the_rule.clone(),
                ["lost", "back within the grace period"],
            ),
            (
                "back, after an unanswered question",
                RuleIn::Now,
                vec![Ok(true), Err(timed_out()), Ok(true)],
                vec![sign(30, NM_LOST), (35, SignalItem::Resubscribed)],
                50,
                None,
                [
                    with_the_rule.to_vec(),
                    vec![nm_lost, "marker", "nm has owner", "read"],
                    vec!["nm has owner", "read"],
                ]
                .concat(),
                ["lost", "back within the grace period"],
            ),
            (
                "gone, without the rule",
                rule_out,
                vec![Ok(true), Ok(false), Ok(false)],
                Vec::new(),
                55,
                taken.clone(),
                asked_without_the_rule.clone(),
                ["lost", "gone"],
            ),
            (
                "gone, with the rule",
                RuleIn::Now,
                vec![Ok(true)],
                vec![sign(30, NM_LOST)],
                50,
                taken.clone(),
                [with_the_rule.to_vec(), vec![nm_lost, "read"]].concat(),
                ["lost", "gone"],
            ),
        ] {
            let (captured, guard) = hytte_config::test_support::capture();
            let (taken, log) = drive_takeover_ruled(
                rule,
                LinkBackend::NetworkManager,
                nm,
                at_seconds(items),
                (0..10).map(|_| Ok(idle())).collect(),
                Duration::from_secs(budget),
            )
            .await;
            drop(guard);
            assert_eq!(taken, taken_want, "{case}: {log:?}");
            assert_eq!(log, log_want, "{case}");
            let said: Vec<String> = [tracing::Level::INFO, tracing::Level::WARN]
                .into_iter()
                .flat_map(|level| captured.messages_at(level))
                .map(nm_step_said)
                .collect();
            assert_eq!(said, said_want, "{case}");
        }
    }
}

// The production reads, through the process-global system connection, against
// a real `dbus-daemon` that counts its `org.freedesktop.network1` activations
// and a scripted networkd, in a re-exec'd child (#1652). A child module, not a
// file under `tests/`, because the reads are private.
#[cfg(all(test, feature = "system-tests"))]
mod real_bus;
