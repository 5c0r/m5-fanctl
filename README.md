# M5 Fanctl / Curve Studio

> [!WARNING]
> **Use at your own risk.** Manual fan overrides replace Aurora’s normal fan control while active. An unsuitable curve can cause overheating, thermal throttling, or shutdown. Start with read-only preview, use manual control only on the supported hardware and kernels below, and do not run it alongside another fan controller. If cooling behaves unexpectedly, choose **Return to Auto** and let Aurora take over.

M5 Fanctl includes a Rust/GPUI desktop application, a systemd controller and the foreground terminal tools for the **16-inch MacBook Pro (2026) with M5 Pro, J716s/T6050**, running Aurora Fedora Remix 45. Supported kernels are **7.4.0-aurora27** ([`ec75a78`](https://github.com/aurora-silicon/linux/tree/ec75a78)) and **7.4.0-aurora29** ([`9a13b0f009c1`](https://github.com/aurora-silicon/linux/tree/9a13b0f009c1)). `status`, `curve` and `watch` are read-only. The service and `control` start disarmed. There is no startup override, CPU/GPU tuning or power-profile switching. Other kernels and incomplete topologies can expose monitoring data without being eligible for manual control.

**Default: leave every fan rule on Auto.** In Low Power, Balanced and Performance, this delegates to Aurora and the SMC, not a homemade copy of the plotted curve. An absent configuration creates no file and activates nothing. The stock plot is always a separate reference; edits in Curve Studio are drafts until explicitly applied.

## Desktop application and service

The GPUI application runs as an ordinary user on Wayland. Use **Live** and **History** to inspect actual fan readings, and **Curves** to compare Aurora's nominal response against a draft. Changing the edit profile does not change the system's power profile. **Save** commits the machine-wide file at `/var/lib/m5-fanctl/profiles.json` without arming; **Apply** confirms and follows the saved rule for the current system profile. **Return to Auto** is an explicit handoff to Aurora. Save and Apply use the desktop's polkit authorization prompt, never `sudo` inside the GUI.

An applied rule can continue when the desktop window closes. The on-demand service is the single fan writer and uses the same session lock as the CLI; quit `run`/`control` before launching it. The service does not reapply a rule after a restart. Before taking over, it obtains logind's bounded sleep delay; on a sleep request it stops renewing, attempts handoff and releases the delay. Wake remains disarmed. A failed handoff is reported as unconfirmed; never try to bypass a kernel guard hold.

### Set speeds by RPM or percentage

The fan-link selector offers **Independent**, **Same change**, and **Same RPM**. Same change moves both targets by the same number of RPM without removing any difference between them. Same RPM matches the draft rule to the selected fan's speeds, limited to what both fans can request (1,350–5,349 RPM on the J716s). It affects only the rule you are editing and can be undone. Saved curves store the resulting pair of RPMs, so no migration is needed.

Select a Fixed RPM fan or a curve point, then open the editor's **RPM** or **%** entry. Enter a whole RPM or a percentage with up to two decimal places. Percentage uses the selected fan's hardware span, or the common span in Same RPM mode. **0% is minimum RPM**, not off; 100% in Same RPM is 5,349 RPM for both. Numeric entry is a draft edit and rejects values that violate a fan limit or neighboring curve point. The 80°C safeguard still requests each fan's own maximum.

On the desktop, click a fan’s speed or press `e` to open numeric entry. In the terminal, press `r` for RPM or `%` for percentage; `Tab` switches units while entering a number. In either editor, `Enter` commits it to the draft and `Esc` cancels. Save separately to keep the rule, or use Apply with confirmation to run it.

### Build and preview on Fedora

Use current stable Rust and the [GPUI Wayland build prerequisites](https://gpui.rs/docs/platforms/linux/), including the Fontconfig, FreeType, Wayland and xkbcommon development packages plus the Vulkan loader and a working graphics driver:

```sh
cd ~/Projects/m5-fanctl
cargo build --locked --release --workspace --features service
./target/release/m5-fanctl-gui --preview
```

`--preview` is read-only: it does not activate the service, save rules or issue fan requests. To build the local Fedora RPM, also install `rpm-build`, `desktop-file-utils` and `systemd-rpm-macros`, then run as a normal user:

```sh
bash packaging/build-rpm.sh
```

The build produces the RPM under `target/rpm/RPMS/`. Install that RPM with `dnf install` when you want to try it, then open **M5 Fan Control** from the app launcher. The package does not arm a rule, enable boot-time control, overwrite saved curves or modify the development binary in `/usr/local/bin`.

If the desktop is closed or unavailable, `/usr/bin/m5-fanctl service-auto` requests handoff through the service. As a recovery option after stopping the service, the original privileged `m5-fanctl auto` can release both verified endpoints directly. Do not start a second fan writer to recover a stuck handoff.

## What macOS and Aurora do

Apple [documents](https://support.apple.com/en-us/101576) that fan response depends on internal sensors, workload and ambient temperature; [Low Power reduces fan noise and High Power permits higher speeds](https://support.apple.com/en-us/101613). The public material checked does not expose a complete macOS RPM-versus-temperature curve. [Notebookcheck’s 16-inch M5 Pro test](https://www.notebookcheck.net/Apple-MacBook-Pro-16-2026-Review-M5-Pro-makes-one-of-the-best-multimedia-laptops-even-better.1245523.0.html#c15758362) observed fans often off in everyday use, about 1,400 RPM at its quiet first stage, ~2,600 RPM in gaming, and about 3,600 RPM in Automatic / 4,600 RPM in High Power for its own heavy test, at 41.6 / 49.6 dB(A) respectively in those conditions (High Power peaked at 51.7). These are acoustic reference points, not Apple’s temperature knots or necessarily both fans’ individual speeds. Aurora’s [macOS profile comparison](https://github.com/aurora-silicon/linux/pull/1656) describes package power and clocks, not a macOS fan table. [Later Aurora fan policy work](https://github.com/aurora-silicon/linux/pull/9232) changes the profile curves on newer revisions; it does not describe this installed kernel.

On both supported kernels, [`macsmc_fans`](https://github.com/aurora-silicon/linux/blob/ec75a78/drivers/hwmon/macsmc-hwmon.c#L2664-L2855) provides one base thermal staircase: 10% at 65°C, another 10% every 3°C, full at 92°C. Here, `apple-clpc` [offers](https://github.com/aurora-silicon/linux/blob/ec75a78/drivers/soc/apple/clpc.c#L676-L700) all three profiles, so Balanced starts its cap ramp from 90°C, Low Power from 96°C, both to full at the lesser of the die passive and effective guard limits (both 100°C here). Performance follows the base. The profile does not cap independent GPU or guard requests. The [driver maps](https://github.com/aurora-silicon/linux/blob/ec75a78/drivers/hwmon/macsmc-hwmon.c#L1061-L1184) a positive demand to `min + demand × (max − min)`, not to a percentage of maximum RPM. Fan 1 is 1,350–5,349 RPM and Fan 2 is 1,350–5,777 RPM. Zero *thermal demand* is not a request for stopped fans.

```text
 °C   Kernel base / Performance   Balanced       Low Power      Base RPM F1 / F2
 65   #                           .              .                 1749 / 1792
 68   ##                          .              .                 2149 / 2235
 71   ###                         .              .                 2549 / 2678
 74   ####                        .              .                 2949 / 3120
 77   #####                       .              .                 3349 / 3563
 80   ######                      .              .                 3749 / 4006
 83   #######                     .              .                 4149 / 4448
 86   ########                    .              .                 4549 / 4891
 89   #########                   .              .                 4949 / 5334
 90   #########                   .              .                 4949 / 5334
 92   ##########                  ##             .                 5349 / 5777
 94   ##########                  ####           .                 5349 / 5777
 96   ##########                  ######         .                 5349 / 5777
 98   ##########                  ########       #####             5349 / 5777
100   ##########                  ##########     ##########        5349 / 5777
      # = 10% of each fan's min–max span; . = no nominal thermal request
```

This is the **nominal rising thermal request**, not a macOS curve, measured RPM or the firmware's internal controller. The kernel uses the die hotspot (`TCMb` on this board), with a PMP hotspot if available. On its 3 s governor period, a rising gap over 0.5°C below 95°C advances the filtered temperature by one third of the gap; falls and readings at or above 95°C are immediate. The first state releases strictly below 59°C; later states release 3°C below entry. GPU demand can be larger than thermal demand. The driver also accounts for an SMC floor and a 30 s full-span downward ramp before returning to firmware when total demand is zero. Curve Studio shows the actual kernel `cur_state`; it does not read the zone’s `temp` attribute, which would advance this kernel’s filter.

### Override safety and handoff

- A non-Auto rule uses the **hottest raw** of `TCMb TVD0 TVDA TVDG TVDM TVDP TVDc`, not the kernel’s filtered temperature. A Curve interpolates each fan separately and hands off below its first knot; Fixed RPM requests the pair exactly.
- While following a non-Auto rule, the app requests **5,349 / 5,777 RPM at or above 80°C**, holds until **strictly below 75°C**, then resumes the applicable rule. This is an application rule, not a thermal limit imposed on the CPU. Short spikes can still trigger it. This protection requires the foreground process to run; it never starts cooling in preview, disarmed or Auto.
- The independent [J716s kernel guard](https://github.com/aurora-silicon/linux/blob/ec75a78/arch/arm64/boot/dts/apple/t6050-j716s.dts#L508-L531) can force both fans to maximum at 100°C and holds until below 90°C. `EAGAIN` may be a guard hold, even when asking to release. This application cannot prevent the machine’s independent thermal protections from operating. Do not bypass them or change kernel options.
- [A target is a setpoint, not ownership](https://github.com/aurora-silicon/linux/blob/ec75a78/drivers/hwmon/macsmc-hwmon.c#L501-L518). The cards separate actual tachometer RPM, readback target and this session’s request. A successful [zero write hands back to the kernel/firmware](https://github.com/aurora-silicon/linux/blob/ec75a78/drivers/hwmon/macsmc-hwmon.c#L1232-L1367); it does not command 0 RPM. A zero reading does not identify who controls the fan. Do not run another fan writer: sysfs has no exclusive owner. Fanctl locks out other fanctl control sessions and refuses to take over from the Aurora diagnostics guard service or a live guard PID.

## Standalone CLI preview and install

Use a normal user with a native linker/toolchain (GCC, glibc development headers, `curl`), and a UTF-8 terminal with mouse reporting if available. Reuse an existing Rust 1.89+ with Cargo, or install stable through the [official per-user rustup installer](https://rust-lang.github.io/rustup/installation/other.html). Do not run rustup as root. If you have rustup but an older or missing stable toolchain, use `rustup toolchain install stable --profile minimal` and prefix the Cargo commands with `RUSTUP_TOOLCHAIN=stable` if your default is not stable.

```sh
set -o pipefail
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
export PATH="$HOME/.cargo/bin:$PATH"
rustc --version
cargo --version
```

From `~/Projects/m5-fanctl`, build and preview as your normal user. If `/usr/local/bin/m5-fanctl` exists, compare it with the built binary first (for example with `cmp`) and do not overwrite unrelated software. Install only if you intend to use privileged control. The installed native binary needs no Rust runtime, kernel modification, daemon or power configuration. Do not use `sudo` to run a binary out of a user-writable checkout.

```sh
cd ~/Projects/m5-fanctl
cargo build --locked --release
./target/release/m5-fanctl status
./target/release/m5-fanctl curve --profile balanced
./target/release/m5-fanctl watch
sudo /usr/bin/install -o root -g root -m 0755 target/release/m5-fanctl /usr/local/bin/m5-fanctl
/usr/local/bin/m5-fanctl watch
sudo /usr/local/bin/m5-fanctl control
# Recovery after the dashboard exits, if needed:
sudo /usr/local/bin/m5-fanctl auto
```

`curve --profile` compares an existing Aurora profile without changing it. In shared scope the override preview stays the same while the stock comparison changes. `watch` never saves or applies, even when run as root. The tool does not install itself or exercise live fan writes during its tests.

### Development runner (no dashboard)

To try the foreground runner without replacing the installed dashboard, build normally and install a separate root-owned development copy. If the destination already exists, first compare or verify that it is your previous development copy.

```sh
cd ~/Projects/m5-fanctl
cargo build --locked --release
sudo /usr/bin/install -o root -g root -m 0755 target/release/m5-fanctl /usr/local/bin/m5-fanctl-dev
sudo /usr/local/bin/m5-fanctl-dev run
```

`run` reads the same saved fan rules as `control`, prints what it would apply, and waits for **`y`** in the terminal. It then follows the shared rule or the saved rule for the active power profile without changing that profile. If all applicable rules are Auto, Aurora keeps control and the runner does not write fan targets. To test a custom rule, save it in `control` and close that session first. To change a running rule, quit and restart `run` after saving the change; it never reloads settings in the background.

Press **`q`**, **`a`**, or **Ctrl-C** to hand back and exit. The runner uses the same lease and fault checks as the dashboard and will stop rather than renew on a fault. Only **Fixed RPM** and **Curve** use the app’s 80°C max-fan rule and below-75°C release threshold; **Auto** leaves cooling to Aurora. It is not a service, and it cannot run at the same time as another fanctl control session.

## Preview → edit → save → arm → Auto

The Curves plot spans **0–100°C**. A curve requests RPM from its first point upward, and hands back to Aurora below that point. To control fans below 40°C, drag the first point left to the temperature where you want the override to start (for example 30°C), then save and apply. Set the first point to 0°C to cover all nonnegative readings. Use the same updated binary for editing and running a 0°C curve; older builds reject a 0°C point.

1. Start `watch` for the live baseline in a normal workload. Use Tab/Shift-Tab or click **Live**, **Curves**, **History**. Click a metric tile to inspect that series in History. Use `[`/`]` or the range buttons (1/5/10 minutes), hover or use Left/Right for the time cursor, and Esc for newest. The dashboard keeps sampling while you inspect.
2. In **Curves**, pick **Fan rules** with `g` or click the scope. **One for all** means one rule across the *power profiles*, not identical RPMs for the two fans. In **By power profile**, `p` or the profile picker selects which rule you are editing, without changing **Active power profile**. The first Auto → Fixed RPM edit (`m`) starts at both minima. Auto → Fixed RPM → Curve seeds four points at 55/65/70/75°C at 10/30/45/60% of each fan’s span; these are not Apple’s points or a tuned preset. Below 55°C the untouched curve seed requests nothing. Hover over the chart or press `h` then Left/Right to inspect stock and draft RPMs; Esc returns to editing.
3. Drag a knot or an RPM slider with the left button. A plot drag changes the shared temperature and the selected fan’s RPM. `1`/`2` selects a fan; `b` cycles Independent, Same change, and Same RPM, regardless of whether the rule is shared across power profiles. Use numeric entry for an exact value. Mouse edits snap to 50 RPM within bounds; the exact endpoints are available. With the keyboard, Up/Down picks a knot, `+`/`-` adjusts by 100 RPM, and Left/Right adjusts temperature by 1°C. Click **Add point** or press `i` to insert one point after the selected point, up to eight in total; `d` deletes the selected point. Esc, focus loss, resizing, changing tabs or releasing a drag outside its editor cancels that gesture. `u` or **Undo** backs out one edit in the current slot. `NO_COLOR=1` gives a monochrome view. Below 80×24 editing is hidden; monitoring and Auto/Quit still work.
4. Open installed `control` to make lasting edits. `s` (**Save**) writes the scope and all four drafts to the root-owned `/var/lib/m5-fanctl/profiles.json`. It **does not arm**. Enter/**Apply** shows the applicable rules and a live proposed request; a new `y` confirms. Without confirmation the rules stay disarmed, including saved rules when reopening the tool. There are no edits or saves while following a rule.
5. Press **`a`** or click **Auto** at any time for immediate disarm and handoff of the requests this session attempted. Choosing **Auto** as the *mode on a draft* only edits that rule. Press `q` to exit with handoff; Ctrl-C/Z also exits. If the controller is killed or frozen it stops renewing: on this machine expect the effective 120 s lease from each fan’s last successful write plus the kernel’s watch interval (normally 2 s), subject to independent guard/thermal behavior. If release is unconfirmed, let the machine cool under its own policy without other writers, then deliberately retry `a` or exit and run the installed `auto` command. A corrupt file blocks Save/Apply, not `status`, stock charts or `auto`. Fix the disk file and reopen the dashboard; never work around a rejected release.

**One shared curve:** choose **One for all**, edit the shared curve, then Save and Apply. If the system switches power profile on its own, your rule stays unchanged, with the same fan lease and hot latch. **Only Balanced custom:** choose **By power profile**, edit Balanced while leaving Low Power and Performance on Auto, then Save and Apply. The foreground session follows the observed profile, hands back when the system goes to an Auto profile, and does not change any profile itself. Shared Auto also hands back, so Aurora can still behave differently in each system profile.

For evaluating an alternative, compare with stock under the same ordinary workload, ambient conditions and AC/battery state. Watch peak and sustained raw temperatures, time above 75°C, time spent at maximum and audible speed swings. Do not treat a modeled setpoint as measured RPM, or a lower temperature at higher fan speed as a free improvement. Do not stress the machine, force heat or change power modes for this check.

### Example settings (not the default)

```json
{
  "scope": "by-profile",
  "shared": {"mode": "fixed", "rpm": [2500, 2700]},
  "low-power": {"mode": "auto"},
  "balanced": {"mode": "curve", "points": [[55, 1500, 1500], [65, 2200, 2400], [75, 3800, 4100]]},
  "performance": {"mode": "fixed", "rpm": [3000, 3200]}
}
```

The shared rule is used only in `one-for-all`; the named rules only in `by-profile`. Curve points use whole °C between 0 and 79, in increasing order with both RPM columns nondecreasing. To try the Balanced-only workflow above, leave Performance on Auto instead of using the example’s fixed rule. This example is not an empirically optimized curve and is never loaded automatically by installation.

**Optional owner-operated handoff check:** at idle below 75°C with no competing writer, open the installed `control` and preview Fixed RPM at 2,550/2,550 RPM (from both 1,350 minima, use `b` and twelve `+` presses). Apply and confirm `y`, observe the requests and actual readings separately, then press `a` and `q`. Check for accepted handoff, not for the fans to stop. No stress test, thermal emulation or profile change is necessary.
