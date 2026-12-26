# Reach

One keyboard and mouse across your Omarchy machines. Push the cursor off the edge of one screen and it carries on onto the next machine. Your keyboard and clipboard follow along.

## Setup

Reach comes with Omarchy and works between the machines in your Circle. Put them in the order they sit on your desk, on any one of them, and the others follow:

```sh
omarchy circle add laptop
reach arrange laptop desktop
```

## Using it

- Move the cursor off a screen edge that has a machine next to it, and keep going. Walk it back the same way.
- Text, images and copied files' paths come along on the clipboard. Passwords copied from a password manager stay where they are.
- Stuck? Hold left Ctrl + Shift + Alt + Super to pull input back to the machine whose keyboard you're using.

`reach check` shows which edge leads where and whether each machine can be reached. `reach arrange` with no names clears the row.

## Good to know

- Everything goes through Circle's SSH. Reach opens no port of its own.
- Machines sit in one row, left to right.
- It needs Hyprland.

## Building it

```sh
cargo build --release
cargo test
```

Run it with `REACH_DEBUG=1` for detailed logs. The code's comments explain how it works, starting in `src/wl.rs` and `src/core.rs`.

## License

[MIT](LICENSE)
