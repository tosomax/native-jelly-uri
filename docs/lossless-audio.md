# Lossless audio to a receiver

Many LG televisions cannot decode DTS, and none plays Dolby TrueHD from an app. With an AV receiver
or soundbar, Native Jelly can send these soundtracks to it unchanged, and the receiver decodes them.

**Turn it on**

1. Connect the receiver by HDMI eARC/ARC or optical, and make it the TV's sound output
   (*Settings → Sound → Sound Out*).
2. Set *Settings → Sound → Advanced Settings → Digital Sound Output* to **Pass Through**.
3. In Native Jelly, open *Settings → Video & playback* and turn on **DTS to receiver**, **Dolby
   TrueHD to receiver**, or both. Leave a format off if your receiver or soundbar does not decode it:
   that format then plays the way it does without a receiver.

The settings are used only while the sound goes to a receiver, and the output is checked again at the
start of every playback: on the TV's own speakers these bitstreams would be loud noise, so there the
TV's ordinary audio path is used.

**What reaches the receiver**

| Soundtrack | Without HBR | With HBR (rooted TV, see below) |
|---|---|---|
| DTS | DTS 5.1 core | DTS |
| DTS-HD MA | full DTS-HD MA up to about 6 Mb/s on webOS 6 over HDMI; otherwise its DTS 5.1 core | full rate |
| DTS:X | its DTS-HD MA or DTS core layers, as above | DTS:X |
| Dolby TrueHD / Atmos | converted to Dolby Digital on the TV | TrueHD and Atmos |

On webOS 25 the full DTS-HD/TrueHD carrier is not used (it stays webOS 6 only): with **DTS to
receiver** on, the sound output on a receiver and *Digital Sound Output* on Pass Through (or
Auto), only the DTS 5.1 core is sent, as IEC 61937 bursts in stereo PCM — **experimental and
unverified** on webOS 25. Do not judge it by the receiver's display: many receivers show nothing
at all for a DTS core or DTS-HD MA (some label only DTS:X and Dolby Atmos), so an unchanged
display is the expected outcome even when the bitstream is correct. The check is in the app's
log marker lines (`audio: …`) and on the TV side, as described in
[playback-settings.md](playback-settings.md) — never in a display label. On a rooted webOS 25
set with dts_restore_plus detected, **DTS to receiver** alone (no developer trigger) now keeps
the DTS track admitted; the core route above is still the unverified part. Detection reads only
the patch's configuration line, not whether its decoder actually loaded: **if the patch is not
working, the DTS track can play silently** — turn **DTS to receiver** off and the server converts
the track instead. With a soundbar that does not declare DTS-HD in its eARC format list (such
as a Samsung HW-Q70T, which plays DTS:X anyway), what the patch does with DTS depends on the
DTS Enabler app's *My receiver plays DTS-HD anyway* switch: off, the patch decodes DTS on the
TV; on, DTS goes to the soundbar as a bitstream. (On the owner's Q70T setup that switch is on,
so bitstream is the expected state and a `decode` marker in the log would be an anomaly to
report, not a normal outcome.) Native Jelly never reads the soundbar's declared format list
to make this decision — it only reports the patch's markers in its log (`audio: dts markers …`)
so you can see which side the patch is on. (The `nocore25` switch mentioned in the developer
docs exists only in development builds; it is not a setting you can use — the setting above is
the way to stop this route.)

A TV that had the earlier single *Lossless audio to receiver* setting on starts with both turned on.

**HBR on rooted TVs.** Full-rate DTS-HD MA, DTS:X and TrueHD/Atmos need the TV's HDMI eARC link in
its 8-channel high-bitrate mode, which LG does not open to apps. On a rooted TV the `earc_route`
kernel module from [dts_restore_plus](https://github.com/josippapez/dts_restore_plus) can. Native
Jelly does not *include* the kernel module in the app: it uses HBR automatically whenever a package
on the TV provides the module's `/dev/earc_route` lease node in Native Jelly's sandbox (the node is
checked against the kernel's `earc_route` device before it is leased), and behaves exactly as
without HBR when none does. On a rooted webOS 6 TV it can also download and install the module on
request — the next paragraph.

On a rooted webOS 6 TV (kernel 4.4, Homebrew Channel) there are two ways to install it, both opt-in:

- **From Native Jelly.** With DTS or TrueHD to receiver on, *Settings → Video & playback* shows
  *Atmos, TrueHD and DTS:X (root)*. Choose **Download and install** and confirm: Native Jelly
  downloads the module from this repository at a pinned commit, refuses it unless its SHA-256 matches
  the one built into the app, and installs it as root through the Homebrew Channel, loaded now and at
  every start of the TV. **Remove** undoes it.
- **With Native Jelly HBR**, a small companion app in [`companion/hbr/`](../companion/hbr/) that does
  the same in five guided steps.

The module runs in the TV's kernel, so use it at your own risk. dts_restore_plus's **DTS Enabler**
(2.86.9 and later) ships the same module with these HBR hooks, switched off, and leaves apps to
switch them on themselves. With it installed, Native Jelly's install uses DTS Enabler's module
instead of loading a second one: it only switches HBR on and puts the lease node in Native Jelly's
sandbox, and **Remove** puts DTS Enabler's settings back. Tested on an LG C1 (webOS 6) with a Sony STR-DN1080 and with an LG
soundbar on eARC.

How each route works, for developers: [playback-settings.md](playback-settings.md).
