# src/ascii_art/video_renderer.py
import os
import queue
import sys
import threading
import time

import cv2
from PIL import Image

from . import charset as charset_mod
from . import converter, image_resize, ui

# Import Rust renderer
try:
    from .ascii_art_rs import (
        render_color_diff_to_string,
        render_fill_diff_to_string,
        render_fill_hd_diff_to_string,
        render_fill_hd_to_string,
        render_fill_to_string,
        render_frame_to_string,
        render_grayscale_to_string,
        reset_diff_state,
    )
except ImportError:
    render_color_diff_to_string = None
    render_fill_diff_to_string = None
    render_fill_hd_diff_to_string = None
    render_fill_hd_to_string = None
    render_fill_to_string = None
    render_frame_to_string = None
    render_grayscale_to_string = None
    reset_diff_state = None

# Keep references to the original Rust callables so tests that monkeypatch
# render_*_to_string continue to intercept calls with their legacy signatures.
_ORIG_RENDER_FRAME = render_frame_to_string
_ORIG_RENDER_GRAYSCALE = render_grayscale_to_string
_ORIG_RENDER_FILL = render_fill_to_string
_ORIG_RENDER_FILL_HD = render_fill_hd_to_string
_ORIG_RENDER_FILL_DIFF = render_fill_diff_to_string
_ORIG_RENDER_FILL_HD_DIFF = render_fill_hd_diff_to_string
_ORIG_RENDER_COLOR_DIFF = render_color_diff_to_string

_SENTINEL = object()
_SEEK_SECONDS = 10.0


class _FrameSize:
    """Lightweight width/height adapter avoiding Image.fromarray on frame 0."""

    __slots__ = ("width", "height", "size")

    def __init__(self, width, height):
        self.width = int(width)
        self.height = int(height)
        self.size = (self.width, self.height)


class _TerminalKeyReader:
    """Non-blocking terminal key reader for playback controls.

    Uses cbreak mode on POSIX (keeping Ctrl+C -> KeyboardInterrupt intact) and
    msvcrt on Windows. When stdin is not a TTY (pipes, redirects, pytest), it
    acts as a zero-overhead no-op.
    """

    def __init__(self):
        self._fd = None
        self._old_termios = None
        self._is_windows = os.name == "nt"
        self.interactive = False

    def __enter__(self):
        try:
            if not sys.stdin or not sys.stdin.isatty():
                return self
        except Exception:
            return self

        if self._is_windows:
            self.interactive = True
            return self

        try:
            import termios
            import tty

            fd = sys.stdin.fileno()
            self._old_termios = termios.tcgetattr(fd)
            tty.setcbreak(fd)
            self._fd = fd
            self.interactive = True
        except Exception:
            self._fd = None
            self._old_termios = None
            self.interactive = False

        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        if self._fd is not None and self._old_termios is not None:
            try:
                import termios

                termios.tcsetattr(self._fd, termios.TCSADRAIN, self._old_termios)
            except Exception:
                pass
        self._fd = None
        self._old_termios = None
        self.interactive = False

    def poll_key(self, timeout=0.0):
        """Return 'space', 'left', 'right', or None without blocking past timeout."""
        if not self.interactive:
            return None

        if self._is_windows:
            import msvcrt

            deadline = time.monotonic() + max(0.0, timeout)
            while True:
                if msvcrt.kbhit():
                    ch = msvcrt.getch()
                    if ch == b" ":
                        return "space"
                    if ch in (b"\xe0", b"\x00"):
                        if msvcrt.kbhit():
                            ch2 = msvcrt.getch()
                            if ch2 == b"M":
                                return "right"
                            if ch2 == b"K":
                                return "left"
                    return None
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                time.sleep(min(remaining, 0.01))

        import select

        ready, _, _ = select.select([self._fd], [], [], max(0.0, timeout))
        if not ready:
            return None

        ch = os.read(self._fd, 1)
        if ch == b" ":
            return "space"
        if ch == b"\x1b":
            r2, _, _ = select.select([self._fd], [], [], 0.01)
            if not r2:
                return None
            ch2 = os.read(self._fd, 1)
            if ch2 in (b"[", b"O"):
                r3, _, _ = select.select([self._fd], [], [], 0.01)
                if not r3:
                    return None
                ch3 = os.read(self._fd, 1)
                if ch3 == b"C":
                    return "right"
                if ch3 == b"D":
                    return "left"
        return None


def _create_key_reader():
    """Factory for the terminal key reader (overridable in tests)."""
    return _TerminalKeyReader()


def _compute_seek_target(current_frame_idx, delta_seconds, fps, total_frames):
    """Compute a clamped 0-based target frame index for relative seeking.

    - Backward seeks with less than ``|delta_seconds|`` available clamp to 0.
    - Forward seeks with less than ``delta_seconds`` available clamp to
      ``total_frames - 1`` when total frame count is known (> 0).
    """
    delta_frames = int(round(delta_seconds * fps))
    target = current_frame_idx + delta_frames
    if target < 0:
        return 0
    if total_frames > 0 and target >= total_frames:
        return total_frames - 1
    return target


def _seek_to_frame(cap, target_frame, current_frame_idx):
    """Seek ``cap`` to ``target_frame`` and return ``(ok, frame, landed_idx)``.

    If ``target_frame`` fails to decode (for example, when a container has no
    reliable ``CAP_PROP_FRAME_COUNT`` or over-reports it by a few frames),
    fall back safely via binary search to the last readable frame between
    ``current_frame_idx`` and ``target_frame``.
    """
    cap.set(cv2.CAP_PROP_POS_FRAMES, target_frame)
    ret, frame = cap.read()
    if ret and frame is not None:
        return True, frame, target_frame

    # Backward seek failed or already at/before start: try frame 0.
    if target_frame <= current_frame_idx:
        cap.set(cv2.CAP_PROP_POS_FRAMES, 0)
        ret, frame = cap.read()
        if ret and frame is not None:
            return True, frame, 0
        return False, None, current_frame_idx

    # Forward seek overshot the true end of stream: binary search for the
    # highest readable frame in [current_frame_idx, target_frame - 1].
    lo = max(0, current_frame_idx)
    hi = target_frame - 1
    best_frame = None
    best_idx = current_frame_idx

    while lo <= hi:
        mid = (lo + hi) // 2
        cap.set(cv2.CAP_PROP_POS_FRAMES, mid)
        ok, candidate = cap.read()
        if ok and candidate is not None:
            best_frame = candidate
            best_idx = mid
            lo = mid + 1
        else:
            hi = mid - 1

    if best_frame is not None:
        # Leave capture positioned right after best_idx so subsequent reads continue cleanly.
        cap.set(cv2.CAP_PROP_POS_FRAMES, best_idx + 1)
        return True, best_frame, best_idx

    return False, None, current_frame_idx


class _FramePrefetcher:
    """Background producer that decodes, resizes, and optionally color-converts video frames.

    Because OpenCV's ``cap.read()``, ``cv2.resize()``, and ``cv2.cvtColor()``
    release the Python GIL, running them on a worker thread overlaps decoding
    frame N+1 with rendering, terminal I/O, and pacing for frame N.
    """

    def __init__(self, cap, target_w, target_h, needs_rgb, maxsize=2):
        self._cap = cap
        self._target_w = target_w
        self._target_h = target_h
        self._needs_rgb = needs_rgb
        self._queue = queue.Queue(maxsize=maxsize)
        self._stop = threading.Event()
        self._thread = threading.Thread(
            target=self._run, name="asciify-video-prefetch", daemon=True
        )

    def start(self):
        self._thread.start()
        return self

    def _run(self):
        try:
            while not self._stop.is_set():
                ret, frame = self._cap.read()
                if not ret:
                    break

                frame_resized = image_resize.resize_video_frame(
                    frame,
                    self._target_w,
                    self._target_h,
                )
                if self._needs_rgb:
                    frame_ready = cv2.cvtColor(frame_resized, cv2.COLOR_BGR2RGB)
                else:
                    frame_ready = frame_resized

                while not self._stop.is_set():
                    try:
                        self._queue.put(frame_ready, timeout=0.05)
                        break
                    except queue.Full:
                        continue
        finally:
            # Always signal EOF so the consumer never blocks forever.
            while True:
                try:
                    self._queue.put(_SENTINEL, timeout=0.05)
                    break
                except queue.Full:
                    if self._stop.is_set():
                        try:
                            self._queue.get_nowait()
                        except queue.Empty:
                            pass

    def get(self):
        item = self._queue.get()
        return None if item is _SENTINEL else item

    def get_nowait_if_available(self):
        """Non-blocking pop used when dropping stale frames to catch up."""
        try:
            item = self._queue.get_nowait()
        except queue.Empty:
            return False, None
        if item is _SENTINEL:
            return True, None
        return True, item

    def stop(self):
        self._stop.set()
        # Drain any pending item so the producer thread can exit immediately.
        while True:
            try:
                self._queue.get_nowait()
            except queue.Empty:
                break
        self._thread.join(timeout=1.0)


def _prepare_frame(frame, target_w, target_h, needs_rgb):
    frame_resized = image_resize.resize_video_frame(frame, target_w, target_h)
    if needs_rgb:
        return cv2.cvtColor(frame_resized, cv2.COLOR_BGR2RGB)
    return frame_resized


def _can_write_stdout_directly():
    """True only when stdout is the real interactive TTY (never pytest capsys/pipes)."""
    try:
        return bool(sys.stdout is sys.__stdout__ and sys.stdout.isatty())
    except Exception:
        return False


def play_video(filepath, args):
    """
    Plays a video file as ASCII art in the terminal.

    Interactive controls (when stdin is a TTY):
    - Space: pause / unpause
    - Right arrow: pause -> seek forward 10s (clamped to end) -> unpause
    - Left arrow: pause -> seek backward 10s (clamped to start) -> unpause
    """
    fill = bool(getattr(args, "fill", False))
    fill_hd = bool(getattr(args, "fill_hd", False))

    if fill and fill_hd:
        print("❌ Error: --fill and --fill-hd cannot be used together.")
        return

    if (fill or fill_hd) and getattr(args, "charset", None) is not None:
        print("❌ Error: --charset/-c cannot be used with --fill or --fill-hd.")
        return

    cap = cv2.VideoCapture(str(filepath))
    if not cap.isOpened():
        print(f"❌ Error: Could not open video file '{filepath}'.")
        return

    prefetcher = None
    cursor_hidden = False

    try:
        # 1. Get Video Properties
        fps = cap.get(cv2.CAP_PROP_FPS)
        if fps <= 0:
            fps = 30.0
        frame_delay = 1.0 / fps

        raw_frame_count = cap.get(cv2.CAP_PROP_FRAME_COUNT)
        total_frames = int(raw_frame_count) if raw_frame_count and raw_frame_count > 0 else 0

        # 2. Decode the first frame (used for dimensions AND rendered as frame 0).
        ret, first_frame = cap.read()
        if not ret:
            print("❌ Error: Video is empty or unreadable.")
            return

        # Read dimensions directly from the NumPy shape without cvtColor or Image.fromarray.
        frame_h, frame_w = first_frame.shape[:2]
        frame_size = _FrameSize(frame_w, frame_h)

        # Determine Dimensions
        target_w, target_h = None, None

        if args.width or args.height:
            try:
                target_w, target_h = image_resize.calculate_dimensions(
                    frame_size,
                    args.width,
                    args.height,
                    args.aspect_ratio,
                )
            except ValueError as e:
                print(f"Error: {e}")
                return

        elif args.downsize is not None:
            try:
                factor = float(args.downsize)

                if factor <= 0:
                    raise ValueError

                target_w = int(frame_size.width / factor)
                target_h = int(frame_size.height / factor)

                if target_w < 1 or target_h < 1:
                    raise ValueError

            except ValueError:
                print(
                    "Error: --downsize must be a positive number "
                    "that produces non-zero dimensions."
                )
                return

        else:
            if fill_hd:
                target_w, target_h = image_resize.get_auto_terminal_dimensions_hd(
                    frame_size
                )
            else:
                target_w, target_h = image_resize.get_auto_terminal_dimensions(
                    frame_size
                )

        # Determine Charset (not used in fill modes)
        chars_str = None
        chars_list = None
        if not (fill or fill_hd):
            try:
                chars_str = charset_mod.get_charset(args.charset)
                chars_list = list(chars_str)
            except ValueError as e:
                print(f"Error: {e}")
                return

        # Select differential Rust renderers when available and not overridden
        use_fill_hd_diff = (
            fill_hd
            and render_fill_hd_diff_to_string is not None
            and render_fill_hd_to_string is _ORIG_RENDER_FILL_HD
        )
        use_fill_diff = (
            fill
            and render_fill_diff_to_string is not None
            and render_fill_to_string is _ORIG_RENDER_FILL
        )
        use_color_diff = (
            bool(args.color)
            and not (fill or fill_hd)
            and render_color_diff_to_string is not None
            and render_frame_to_string is _ORIG_RENDER_FRAME
        )

        # Check for Rust support
        if fill_hd and not use_fill_hd_diff and render_fill_hd_to_string is None:
            print(
                "❌ Error: Rust extension not found. Build with 'maturin develop'."
            )
            return
        if fill and not use_fill_diff and render_fill_to_string is None:
            print(
                "❌ Error: Rust extension not found. Build with 'maturin develop'."
            )
            return
        if (
            args.color
            and not (fill or fill_hd)
            and not use_color_diff
            and render_frame_to_string is None
        ):
            print(
                "❌ Error: Rust extension not found. Build with 'maturin develop'."
            )
            return

        # Determine whether the active renderer is an un-monkeypatched Rust
        # function that natively handles OpenCV BGR frames (avoiding cv2.cvtColor).
        if use_fill_hd_diff:
            use_native_rust = render_fill_hd_diff_to_string is _ORIG_RENDER_FILL_HD_DIFF
        elif use_fill_diff:
            use_native_rust = render_fill_diff_to_string is _ORIG_RENDER_FILL_DIFF
        elif use_color_diff:
            use_native_rust = render_color_diff_to_string is _ORIG_RENDER_COLOR_DIFF
        elif fill_hd:
            use_native_rust = render_fill_hd_to_string is _ORIG_RENDER_FILL_HD
        elif fill:
            use_native_rust = render_fill_to_string is _ORIG_RENDER_FILL
        elif args.color:
            use_native_rust = render_frame_to_string is _ORIG_RENDER_FRAME
        else:
            use_native_rust = (
                render_grayscale_to_string is not None
                and render_grayscale_to_string is _ORIG_RENDER_GRAYSCALE
            )

        needs_rgb = bool((args.color or fill or fill_hd) and not use_native_rust)
        direct_stdout = bool(use_native_rust and _can_write_stdout_directly())
        any_diff = bool(use_fill_diff or use_fill_hd_diff or use_color_diff)

        if any_diff and reset_diff_state is not None:
            reset_diff_state()

        ui.clear_terminal()
        ui.hide_cursor()
        cursor_hidden = True

        # Prepare frame 0 and start background decode/resize thread for frames 1+.
        frame_for_render = _prepare_frame(first_frame, target_w, target_h, needs_rgb)
        current_frame_idx = 0
        prefetcher = _FramePrefetcher(
            cap, target_w, target_h, needs_rgb, maxsize=2
        ).start()

        def _render_current_frame(frame_arr):
            if use_fill_hd_diff:
                if use_native_rust:
                    output_str = render_fill_hd_diff_to_string(
                        frame_arr, bgr=True, write_stdout=direct_stdout
                    )
                else:
                    output_str = render_fill_hd_diff_to_string(frame_arr)
                if output_str:
                    sys.stdout.write(output_str)
                    sys.stdout.flush()

            elif use_fill_diff:
                if use_native_rust:
                    output_str = render_fill_diff_to_string(
                        frame_arr, bgr=True, write_stdout=direct_stdout
                    )
                else:
                    output_str = render_fill_diff_to_string(frame_arr)
                if output_str:
                    sys.stdout.write(output_str)
                    sys.stdout.flush()

            elif use_color_diff:
                if use_native_rust:
                    output_str = render_color_diff_to_string(
                        frame_arr, chars_str, bgr=True, write_stdout=direct_stdout
                    )
                else:
                    output_str = render_color_diff_to_string(frame_arr, chars_list)
                if output_str:
                    sys.stdout.write(output_str)
                    sys.stdout.flush()

            elif use_native_rust:
                if fill_hd:
                    output_str = render_fill_hd_to_string(
                        frame_arr, bgr=True, sync_wrap=True, write_stdout=direct_stdout
                    )
                elif fill:
                    output_str = render_fill_to_string(
                        frame_arr, bgr=True, sync_wrap=True, write_stdout=direct_stdout
                    )
                elif args.color:
                    output_str = render_frame_to_string(
                        frame_arr,
                        chars_str,
                        bgr=True,
                        sync_wrap=True,
                        write_stdout=direct_stdout,
                    )
                else:
                    output_str = render_grayscale_to_string(
                        frame_arr,
                        chars_str,
                        sync_wrap=True,
                        write_stdout=direct_stdout,
                    )
                if output_str:
                    sys.stdout.write(output_str)
                    sys.stdout.flush()

            else:
                if fill_hd:
                    body = render_fill_hd_to_string(frame_arr)
                elif fill:
                    body = render_fill_to_string(frame_arr)
                elif args.color:
                    body = render_frame_to_string(frame_arr, chars_list)
                elif render_grayscale_to_string is not None:
                    body = render_grayscale_to_string(frame_arr, chars_list)
                else:
                    pil_frame = Image.fromarray(frame_arr)
                    ascii_grid = converter.image_to_ascii(pil_frame, chars_str)
                    body = "\n".join(
                        "".join(char + " " for char in row) for row in ascii_grid
                    )

                # Single atomic write wrapped in DEC Mode 2026 synchronized output.
                sys.stdout.write(f"{ui.SYNC_START}{ui.CURSOR_HOME}{body}{ui.SYNC_END}")
                sys.stdout.flush()

        def _perform_seek(delta_seconds):
            """Pause -> seek by delta_seconds (clamped) -> unpause."""
            nonlocal prefetcher, frame_for_render, current_frame_idx, paused, next_frame_at

            paused = True
            if prefetcher is not None:
                prefetcher.stop()
                prefetcher = None

            target_idx = _compute_seek_target(
                current_frame_idx, delta_seconds, fps, total_frames
            )
            ok, seeked_frame, landed_idx = _seek_to_frame(
                cap, target_idx, current_frame_idx
            )
            if not ok or seeked_frame is None:
                frame_for_render = None
                paused = False
                return False

            if any_diff and reset_diff_state is not None:
                reset_diff_state()

            frame_for_render = _prepare_frame(
                seeked_frame, target_w, target_h, needs_rgb
            )
            current_frame_idx = landed_idx
            prefetcher = _FramePrefetcher(
                cap, target_w, target_h, needs_rgb, maxsize=2
            ).start()
            paused = False
            next_frame_at = time.monotonic() + frame_delay
            return True

        paused = False
        next_frame_at = time.monotonic() + frame_delay

        with _create_key_reader() as key_reader:
            while True:
                _render_current_frame(frame_for_render)

                # Poll for immediate keypresses (space / arrow keys).
                seeked = False
                key = key_reader.poll_key(0.0)
                if key == "space":
                    paused = not paused
                    if not paused:
                        next_frame_at = time.monotonic() + frame_delay
                elif key == "right":
                    if _perform_seek(_SEEK_SECONDS):
                        seeked = True
                    else:
                        break
                elif key == "left":
                    if _perform_seek(-_SEEK_SECONDS):
                        seeked = True
                    else:
                        break

                if seeked:
                    continue

                # Pause loop: stay on current frame until unpaused or arrow-seeked.
                while paused:
                    key = key_reader.poll_key(0.02)
                    if key == "space":
                        paused = False
                        next_frame_at = time.monotonic() + frame_delay
                    elif key == "right":
                        if _perform_seek(_SEEK_SECONDS):
                            seeked = True
                        else:
                            frame_for_render = None
                        break
                    elif key == "left":
                        if _perform_seek(-_SEEK_SECONDS):
                            seeked = True
                        else:
                            frame_for_render = None
                        break

                if frame_for_render is None:
                    break
                if seeked:
                    continue

                # Deadline-based pacing (accounts for decode + render + PTY write).
                now = time.monotonic()
                sleep_time = next_frame_at - now
                if sleep_time > 0:
                    if key_reader.interactive:
                        interrupted = False
                        while True:
                            remaining = next_frame_at - time.monotonic()
                            if remaining <= 0:
                                break
                            key = key_reader.poll_key(min(remaining, 0.02))
                            if key == "space":
                                paused = True
                                interrupted = True
                                break
                            if key == "right":
                                if _perform_seek(_SEEK_SECONDS):
                                    seeked = True
                                else:
                                    frame_for_render = None
                                interrupted = True
                                break
                            if key == "left":
                                if _perform_seek(-_SEEK_SECONDS):
                                    seeked = True
                                else:
                                    frame_for_render = None
                                interrupted = True
                                break
                        if frame_for_render is None:
                            break
                        if seeked:
                            continue
                        if interrupted and paused:
                            while paused:
                                key = key_reader.poll_key(0.02)
                                if key == "space":
                                    paused = False
                                    next_frame_at = time.monotonic() + frame_delay
                                elif key == "right":
                                    if _perform_seek(_SEEK_SECONDS):
                                        seeked = True
                                    else:
                                        frame_for_render = None
                                    break
                                elif key == "left":
                                    if _perform_seek(-_SEEK_SECONDS):
                                        seeked = True
                                    else:
                                        frame_for_render = None
                                    break
                            if frame_for_render is None:
                                break
                            if seeked:
                                continue
                        else:
                            next_frame_at += frame_delay
                    else:
                        time.sleep(sleep_time)
                        next_frame_at += frame_delay
                else:
                    # Behind schedule: still yield briefly and drop stale queued
                    # frames if more than one full frame behind to stay in sync.
                    time.sleep(0)
                    if now - next_frame_at > frame_delay:
                        while now - next_frame_at > frame_delay:
                            popped, dropped = prefetcher.get_nowait_if_available()
                            if not popped:
                                next_frame_at = now + frame_delay
                                break
                            if dropped is None:
                                # Hit EOF while catching up.
                                frame_for_render = None
                                break
                            current_frame_idx += 1
                            next_frame_at += frame_delay
                        if frame_for_render is None:
                            break
                    else:
                        next_frame_at += frame_delay

                frame_for_render = prefetcher.get()
                if frame_for_render is None:
                    break
                current_frame_idx += 1

    except KeyboardInterrupt:
        ui.clear_terminal()
        print("\nStopped.")

    finally:
        if prefetcher is not None:
            prefetcher.stop()
        if (fill or fill_hd or args.color) and reset_diff_state is not None:
            reset_diff_state()
        if cursor_hidden:
            ui.show_cursor()
        cap.release()
