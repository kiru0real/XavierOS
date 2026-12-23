from __future__ import annotations

import io
import stat
import struct
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

import build
import mkinitramfs
import package_release


class ArchiveExtractionTests(unittest.TestCase):
    def _make_tar(self, path: Path, members: list[tuple[str, bytes, str | None]]) -> None:
        with tarfile.open(path, "w:gz") as archive:
            for name, content, linkname in members:
                info = tarfile.TarInfo(name)
                if linkname is not None:
                    info.type = tarfile.SYMTYPE
                    info.linkname = linkname
                    archive.addfile(info)
                else:
                    info.size = len(content)
                    archive.addfile(info, io.BytesIO(content))

    def test_tar_extracts_regular_file(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "sample.tar.gz"
            output = root / "out"
            self._make_tar(archive, [("bin/tool", b"hello", None)])
            build.safe_extract_tar(archive, output)
            self.assertEqual((output / "bin" / "tool").read_bytes(), b"hello")

    def test_tar_rejects_parent_traversal(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "bad.tar.gz"
            self._make_tar(archive, [("../outside.txt", b"no", None)])
            with self.assertRaises(RuntimeError):
                build.safe_extract_tar(archive, root / "out")
            self.assertFalse((root / "outside.txt").exists())

    def test_tar_rejects_case_insensitive_duplicates(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "duplicate.tar.gz"
            self._make_tar(archive, [("Tool", b"one", None), ("tool", b"two", None)])
            with self.assertRaises(RuntimeError):
                build.safe_extract_tar(archive, root / "out")

    def test_tar_rejects_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "link.tar.gz"
            self._make_tar(archive, [("link", b"", "../../outside")])
            with self.assertRaises(RuntimeError):
                build.safe_extract_tar(archive, root / "out")

    def test_zip_extracts_regular_file(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "sample.zip"
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr("bin/tool.txt", b"hello")
            build.safe_extract_zip(archive, root / "out")
            self.assertEqual((root / "out" / "bin" / "tool.txt").read_bytes(), b"hello")

    def test_zip_rejects_parent_traversal(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "bad.zip"
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr("../outside.txt", b"no")
            with self.assertRaises(RuntimeError):
                build.safe_extract_zip(archive, root / "out")
            self.assertFalse((root / "outside.txt").exists())

    def test_zip_rejects_case_insensitive_duplicates(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "duplicate.zip"
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr("Tool", b"one")
                output.writestr("tool", b"two")
            with self.assertRaises(RuntimeError):
                build.safe_extract_zip(archive, root / "out")

    def test_zip_rejects_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "link.zip"
            info = zipfile.ZipInfo("link")
            info.create_system = 3
            info.external_attr = (stat.S_IFLNK | 0o777) << 16
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr(info, "../../outside")
            with self.assertRaises(RuntimeError):
                build.safe_extract_zip(archive, root / "out")


class InitramfsBuilderTests(unittest.TestCase):
    def test_image_layout_and_file_payload(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            rootfs = root / "rootfs"
            (rootfs / "ETC").mkdir(parents=True)
            (rootfs / "README.TXT").write_bytes(b"hello XavierOS")
            (rootfs / "ETC" / "ISSUE").write_bytes(b"XavierOS test\n")
            output = root / "initramfs.xfs"
            mkinitramfs.build(rootfs, output)
            image = output.read_bytes()
            magic, count, table_offset = struct.unpack_from("<8sII", image, 0)
            self.assertEqual(magic, b"XVRFS001")
            self.assertEqual(count, 3)
            paths: dict[str, bytes] = {}
            for index in range(count):
                offset = table_offset + index * struct.calcsize("<B3xIHHII")
                kind, path_offset, path_len, _reserved, data_offset, data_len = struct.unpack_from("<B3xIHHII", image, offset)
                path = image[path_offset:path_offset + path_len].decode("utf-8")
                payload = image[data_offset:data_offset + data_len] if kind == mkinitramfs.KIND_FILE else b""
                paths[path] = payload
            self.assertIn("ETC", paths)
            self.assertEqual(paths["README.TXT"], b"hello XavierOS")
            self.assertEqual(paths["ETC/ISSUE"], b"XavierOS test\n")

    def test_rejects_case_insensitive_collisions(self) -> None:
        # This tests the collision policy directly because the host filesystem may
        # (as on default Windows volumes) be unable to store Foo.txt and foo.TXT
        # as two distinct entries in the same directory.
        with self.assertRaises(ValueError):
            mkinitramfs._validate_case_insensitive_paths(["Foo.txt", "foo.TXT"])

    def test_rejects_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            outside = Path(temp).parent / "xavieros-test-outside.txt"
            outside.write_text("no", encoding="utf-8")
            try:
                (root / "link.txt").symlink_to(outside)
            except (OSError, NotImplementedError):
                self.skipTest("Symlinks are not supported by this host account")
            with self.assertRaises(ValueError):
                mkinitramfs.build(root, Path(temp) / "out.xfs")
            outside.unlink(missing_ok=True)


class ReleasePackagingTests(unittest.TestCase):
    def test_packages_iso_and_sha256(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "source.iso"
            source.write_bytes(b"test ISO bytes")
            iso, sums = package_release.package_release(source, root / "dist")
            self.assertEqual(iso.name, "xavieros-0.2.7.iso")
            self.assertEqual(iso.read_bytes(), source.read_bytes())
            digest = package_release.sha256_file(iso)
            self.assertEqual(sums.read_text(encoding="ascii"), f"{digest}  {iso.name}\n")


class RepositoryShapeTests(unittest.TestCase):
    def test_desktop_is_wired_for_release_027(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        interrupts = (ROOT / "src" / "interrupts.rs").read_text(encoding="utf-8")
        cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        release = (ROOT / "package_release.py").read_text(encoding="utf-8")
        self.assertIn('mod desktop;', main)
        self.assertIn('desktop::run(&framebuffer, memory_summary, mouse_ready)', main)
        self.assertIn('"DESKTOP"', main)
        self.assertIn('pub fn initialize_ps2_mouse() -> bool', interrupts)
        self.assertIn('pub fn poll_mouse_packet()', interrupts)
        self.assertIn("graphics::fill_rounded_rect_alpha", desktop)
        self.assertIn("graphics::blur_rect", desktop)
        self.assertIn('APP_FILES', desktop)
        self.assertIn('APP_TERMINAL', desktop)
        self.assertIn('APP_NETWORK', desktop)
        self.assertIn('APP_CLOCK', desktop)
        self.assertIn('APP_SETTINGS', desktop)
        self.assertIn('APP_ABOUT', desktop)
        self.assertIn('version = "0.2.7"', cargo)
        self.assertIn('VERSION = "0.2.7"', release)
        self.assertIn('Current version: `0.2.7`', (ROOT / "README.md").read_text(encoding="utf-8"))

    def test_renderer_v3_antialias_and_glass_are_bounded_to_ram_backbuffer(self) -> None:
        graphics = (ROOT / "src" / "graphics.rs").read_text(encoding="utf-8")
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        self.assertIn("pub fn fill_rounded_rect_alpha", graphics)
        self.assertIn("pub fn fill_circle_aa", graphics)
        self.assertIn("pub fn blur_rect", graphics)
        self.assertIn("radius.min(6)", graphics)
        self.assertIn("!is_backbuffer_view(fb)", graphics)
        self.assertIn("origin_x.checked_add(fb.width as usize)", graphics)
        self.assertIn("offset % 4 != 0", graphics)
        self.assertIn("static mut BLUR_ROW", graphics)
        self.assertIn("static mut BLUR_COLUMN", graphics)
        self.assertIn("in_corner_x && in_corner_y", graphics)
        self.assertIn("graphics::blur_rect(fb, window_x, window_y, window_width, window_height, 3)", desktop)
        self.assertIn("graphics::blur_rect(fb, dock_x, dock_y, dock_w, dock_h, 3)", desktop)
        self.assertIn("graphics::fill_rounded_rect_alpha", desktop)

    def test_heap_allocator_checks_headers_ranges_and_bounded_free_list(self) -> None:
        heap = (ROOT / "src" / "heap.rs").read_text(encoding="utf-8")
        self.assertIn("const MAX_FREE_BLOCKS", heap)
        self.assertIn("payload: usize", heap)
        self.assertIn("cookie: usize", heap)
        self.assertIn("allocation_cookie(", heap)
        self.assertIn("header.cookie != allocation_cookie", heap)
        self.assertIn("visited >= MAX_FREE_BLOCKS", heap)
        self.assertIn("user % align_of::<AllocationHeader>() != 0", heap)
        self.assertIn("duplicate free must be rejected", heap)
        self.assertIn("heap accepted a misaligned deallocation pointer", heap)

    def test_beta4_wallpaper_uses_optimized_bilinear_interpolation(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        wallpaper = desktop[desktop.index("fn draw_wallpaper("):desktop.index("fn refresh_clock_live_text(")]
        self.assertIn("bilinear interpolation", wallpaper.lower())
        self.assertIn("interpolate_wallpaper_channel", wallpaper)
        self.assertIn("let mut red_lut = [0u32; 256]", wallpaper)
        self.assertIn("let mut green_lut = [0u32; 256]", wallpaper)
        self.assertIn("let mut blue_lut = [0u32; 256]", wallpaper)
        self.assertIn("let mut source_x_fp = start_x_fp;", wallpaper)
        self.assertIn("source_x_fp = source_x_fp.saturating_add(step_fp);", wallpaper)

    def test_terminal_uses_a_sub_framebuffer_and_window_close_controls(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("terminal_framebuffer.address = unsafe", desktop)
        self.assertIn("terminal_framebuffer.width = content_w as u64", desktop)
        self.assertIn("crate::run_console_window(", desktop)
        self.assertIn("fn run_console_window(", main)
        self.assertIn("if self.windowed", main)
        self.assertIn("close_button_hit(desktop_framebuffer", main)
        self.assertIn("Returning to desktop from Terminal window", main)

    def test_beta4_applications_share_desktop_panel_components(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        for app in ("APP_FILES", "APP_TERMINAL", "APP_NETWORK", "APP_CLOCK", "APP_ABOUT"):
            self.assertIn(app, desktop)
        self.assertIn("fn draw_app_sidebar(", desktop)
        self.assertIn("fn draw_stat_card(", desktop)
        self.assertIn("fn draw_content_row(", desktop)
        self.assertIn('"FILES & STORAGE"', desktop)
        self.assertIn("run_network_action(&mut state, NetworkHit::Gateway)", desktop)
        self.assertIn("run_network_action(&mut state, NetworkHit::Dns)", desktop)
        self.assertIn("run_clock_action(&mut state, ClockHit::SyncNtp)", desktop)
        self.assertIn("run_clock_action(&mut state, ClockHit::SaveTimezone)", desktop)
        self.assertIn('"NETWORK OVERVIEW"', desktop)
        self.assertIn('"TIME & DATE"', desktop)
        self.assertIn('"MEET XAVIEROS"', desktop)

    def test_desktop_mouse_motion_uses_incremental_redraw(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        run_body = desktop[desktop.index("pub(super) fn run("):desktop.index("\nfn render_desktop(")]
        render_body = desktop[desktop.index("fn render_desktop("):desktop.index("\nfn draw_wallpaper(")]
        self.assertIn("restore_cursor_background(&active_framebuffer, &mut cursor_background)", run_body)
        self.assertIn("draw_mouse_cursor_saved(&active_framebuffer, state.mouse_x, state.mouse_y, &mut cursor_background)", run_body)
        self.assertIn("else if dock_repaint || cursor_moved", run_body)
        self.assertIn("restore_dock_label_background(&active_framebuffer, &mut dock_label_background)", run_body)
        self.assertIn("draw_dock(&active_framebuffer, state.selected)", run_body)
        self.assertNotIn("old_x != state.mouse_x || old_y != state.mouse_y {\n                    repaint = true", run_body)
        self.assertNotIn("draw_mouse_cursor(", render_body)
        self.assertLess(render_body.index("save_dock_label_background"), render_body.index("draw_dock(fb, state.selected)"))

    def test_desktop_uses_fullscreen_wallpaper_and_display_profiles(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        limine = (ROOT / "limine.conf").read_text(encoding="utf-8")
        wallpaper = ROOT / "assets" / "wallpaper.rgb"
        self.assertIn('include_bytes!("../assets/wallpaper.rgb")', desktop)
        self.assertIn('const WALLPAPER_WIDTH: usize = 1470;', desktop)
        self.assertIn('const WALLPAPER_HEIGHT: usize = 904;', desktop)
        self.assertEqual(wallpaper.stat().st_size, 1470 * 904 * 3)
        self.assertIn('"DISPLAY & RESOLUTION"', desktop)
        self.assertIn('fn settings_hit_test(', desktop)
        self.assertIn('fn apply_selected_resolution(', desktop)
        self.assertIn('fn set_qemu_vbe_mode(', desktop)
        self.assertIn('VBE_ID_MIN: u16 = 0xB0C0', desktop)
        self.assertIn('"APPLY MODE"', desktop)
        self.assertIn('"USE CURRENT"', desktop)
        run = (ROOT / "run.py").read_text(encoding="utf-8")
        self.assertIn('"-vga", "std"', run)
        for mode in ("1024x768x32", "1280x720x32", "1360x768x32"):
            self.assertIn(f"resolution: {mode}", limine)
        self.assertIn("timeout: 5", limine)

    def test_release_system_menu_has_session_controls_and_power_actions(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        for item in ("DESKTOP", "OPEN TERMINAL", "ABOUT XAVIEROS", "LOCK SCREEN", "SWITCH USER", "LOG OUT", "RESTART", "SHUT DOWN"):
            self.assertIn(item, desktop)
        self.assertIn("fn reboot_from_desktop() -> !", desktop)
        self.assertIn("fn shutdown_from_desktop() -> !", desktop)
        self.assertIn("b'X' => { state.system_menu_open = true", desktop)

    def test_log_out_and_switch_user_both_return_to_login_manager(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        helper = desktop[desktop.index("fn open_login_manager_after_session_end("):desktop.index("const LOGIN_USER_LIMIT:")]
        self.assertIn("if !users::is_live()", helper)
        self.assertIn("users::logout()", helper)
        self.assertIn("login_manager_with_notice(fb, mouse_ready, notice)", helper)
        self.assertIn("state.files = FilesView::new();", helper)
        self.assertIn('"SIGNED OUT — SELECT AN ACCOUNT"', desktop)
        # Both mouse and keyboard menu handlers must use the same session transition.
        self.assertEqual(desktop.count("open_login_manager_after_session_end("), 5)

    def test_qemu_guest_shutdown_is_not_suppressed(self) -> None:
        run = (ROOT / "run.py").read_text(encoding="utf-8")
        self.assertIn('command.extend(["-serial", "stdio", "-monitor", "none"])', run)
        self.assertNotIn('"-no-shutdown"', run)
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        shutdown = desktop[desktop.index("fn shutdown_from_desktop() -> !"):desktop.index("fn halt_desktop() -> !")]
        self.assertIn('in("dx") 0x604u16', shutdown)
        self.assertIn('in("dx") 0xB004u16', shutdown)

    def test_custom_cursor_is_drawn_after_saving_background(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        start = desktop.index("fn draw_mouse_cursor_saved(")
        end = desktop.index("fn save_cursor_background(", start)
        body = desktop[start:end]
        self.assertLess(body.index("save_cursor_background("), body.index("draw_mouse_cursor("))

    def test_custom_cursor_source_is_512px_but_embedded_sprite_is_24px(self) -> None:
        png = (ROOT / "assets" / "cursor.png").read_bytes()
        self.assertEqual(png[:8], b"\x89PNG\r\n\x1a\n")
        width, height, bit_depth, color_type, _compression, _filter, _interlace = struct.unpack(">IIBBBBB", png[16:29])
        self.assertEqual((width, height), (512, 512))
        self.assertEqual(color_type, 6, "PNG must retain RGBA transparency")
        self.assertEqual(bit_depth, 8)
        rgba = (ROOT / "assets" / "cursor.rgba").read_bytes()
        self.assertEqual(len(rgba), 24 * 24 * 4)
        alpha = rgba[3::4]
        self.assertIn(0, alpha, "scaled sprite should preserve transparent pixels")
        self.assertTrue(any(value > 0 for value in alpha), "cursor pixels should remain visible")
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        self.assertIn('include_bytes!("../assets/cursor.rgba")', desktop)
        self.assertIn('const CURSOR_HOTSPOT_X: i32 = 7;', desktop)
        self.assertIn('const CURSOR_HOTSPOT_Y: i32 = 4;', desktop)
        self.assertIn('const CURSOR_WIDTH: usize = 24;', desktop)
        self.assertIn('const CURSOR_HEIGHT: usize = 24;', desktop)
        self.assertIn("fn blend_cursor_pixel(", desktop)
        self.assertIn("fn cursor_has_neighbor(", desktop)

    def test_boot_display_modes_are_vbe_aligned_and_invalid_modes_are_rejected(self) -> None:
        limine = (ROOT / "limine.conf").read_text(encoding="utf-8")
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        modes = [line.strip().split(":", 1)[1].strip() for line in limine.splitlines()
                 if line.strip().startswith("resolution:")]
        self.assertEqual(len(modes), 3)
        for mode in modes:
            width = int(mode.split("x", 1)[0])
            self.assertEqual(width % 8, 0, f"VBE horizontal width must be 8-pixel aligned: {mode}")
        self.assertIn("width: 1360, height: 768", desktop)
        self.assertNotIn("width: 1366, height: 768", desktop)
        self.assertIn("mode.width % 8 != 0", desktop)
        self.assertIn("Framebuffer mode: ", main)
        self.assertIn('serial_write(" pitch=")', main)

    def test_settings_has_select_apply_current_and_guarded_live_vbe_switch(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        self.assertIn("SettingsHit::SelectMode(index)", desktop)
        self.assertIn("SettingsHit::Apply", desktop)
        self.assertIn("SettingsHit::UseCurrent", desktop)
        self.assertIn("state.selected_resolution = (state.selected_resolution + 1) % DISPLAY_MODES.len()", desktop)
        self.assertIn("VBE_INDEX_VIDEO_MEMORY_64K", desktop)
        self.assertIn("DisplayNotice::Unsupported", desktop)
        self.assertIn("DisplayNotice::NotEnoughMemory", desktop)
        self.assertIn("let _ = vbe_program_mode(old_width, old_height);", desktop)

    def test_build_rebuild_tracking_includes_assets(self) -> None:
        run = (ROOT / "run.py").read_text(encoding="utf-8")
        self.assertIn('assets_dir = ROOT / "assets"', run)
        self.assertIn('inputs.extend(path for path in assets_dir.rglob("*") if path.is_file())', run)

    def test_terminal_drains_polled_mouse_stream_while_waiting_for_keyboard(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        console = main[main.index("fn run_console_window("):main.index("fn redraw_input(")]
        hidden_input = main[main.index("fn read_hidden_input("):main.index("fn command_user_add(")]
        self.assertIn("let mouse_packet = interrupts::poll_mouse_packet();", console)
        self.assertIn("let _ = interrupts::poll_mouse_packet();", hidden_input)
        self.assertIn("IRQ12 is intentionally masked", console)

    def test_only_three_markdown_files_are_kept_in_the_root(self) -> None:
        docs = {path.relative_to(ROOT).as_posix() for path in ROOT.glob("*.md")}
        self.assertEqual(docs, {"README.md", "README.ru.md", "CHANGELOG.md"})

    def test_files_panel_supports_directory_navigation_preview_and_writable_operations(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        for declaration in ("struct FilesView", "impl FilesView", "struct FileRow", "struct FilesLayout", "enum FilesHit", "enum NetworkHit", "enum ClockHit"):
            self.assertIn(declaration, desktop)
        for feature in (
            "fn files_set_path(", "fn files_parent_path(", "fn files_activate_row(",
            "fn files_hit_test(", "fn handle_files_hit(", "fn files_commit_prompt(",
            "crate::vfs::list_directory", "crate::vfs::read_file(target, &mut contents)",
            "crate::vfs::mkdir(path)", "crate::vfs::touch(path)", "crate::vfs::remove(path)",
            '"BACK"', '"UP"', '"PREV"', '"NEXT"', '"PIN"', '"FAVORITE"', '"NEW DIR"', '"NEW FILE"', '"DELETE"',
            '"FILE PREVIEW LOADED"', '"WRITES REQUIRE /DISK; OPEN DISK FIRST"',
            'fn files_go_back(', 'fn files_pin_current(', 'fn files_open_favorite(', 'contains_slop(',
        ):
            self.assertIn(feature, desktop)
        # Writes are deliberately limited to the writable /DISK mount.
        helper = desktop[desktop.index("fn files_is_writable_path("):desktop.index("fn files_begin_prompt(")]
        self.assertIn('eq_ignore_ascii_case("/DISK")', helper)
        self.assertIn('eq_ignore_ascii_case("/DISK/")', helper)

    def test_files_toolbar_has_back_favorite_and_visible_status_feedback(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        for feature in (
            "FilesHit::Back => files_go_back(&mut state.files)",
            "FilesHit::Pin => files_pin_current(&mut state.files)",
            "FilesHit::Favorite => files_open_favorite(&mut state.files)",
            "KeyboardKey::Backspace => files_go_back(&mut state.files)",
            "b'B' => files_go_back(&mut state.files)",
            "b'P' => files_pin_current(&mut state.files)",
            "b'V' => files_open_favorite(&mut state.files)",
            '"RETURNED TO PREVIOUS FOLDER"',
            '"CURRENT FOLDER PINNED AS FAVORITE"',
            '"NO FAVORITE YET - OPEN A FOLDER AND PIN IT"',
            'if state.files.notice_len > 0',
        ):
            self.assertIn(feature, desktop)
        self.assertIn('"BACK"', desktop)
        self.assertIn('"FAVORITE"', desktop)
        self.assertIn("side_x + 125", desktop)
        self.assertIn("contains_slop(x, y, 2, 5)", desktop)
        self.assertIn('"ALREADY ON FIRST PAGE"', desktop)
        self.assertIn('"ALREADY ON LAST PAGE"', desktop)

    def test_closing_apps_restores_window_backdrop_without_full_wallpaper_redraw(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        run_body = desktop[desktop.index("pub(super) fn run("):desktop.index("\nfn render_desktop(")]
        render_body = desktop[desktop.index("fn render_desktop("):desktop.index("\nfn draw_wallpaper(")]
        self.assertIn("restore_window_backdrop(&active_framebuffer)", run_body)
        self.assertIn("draw_desktop_chrome(&active_framebuffer", run_body)
        self.assertIn("fn save_window_backdrop(", desktop)
        self.assertIn("fn restore_window_backdrop(", desktop)
        self.assertIn("&& state.open_window == window_before_input", run_body)
        self.assertIn("if window_before_input.is_some() && state.open_window.is_none()", run_body)
        self.assertIn("render_window_only(&active_framebuffer", run_body)
        self.assertNotIn("draw_wallpaper(&active_framebuffer);", run_body)
        self.assertIn("KeyboardKey::Escape => { state.open_window = None; repaint = true; }", run_body)

    def test_wallpaper_has_higher_resolution_source_for_smoother_scaling(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        wallpaper_png = ROOT / "assets" / "wallpaper-hq.png"
        self.assertTrue(wallpaper_png.is_file())
        png = wallpaper_png.read_bytes()
        self.assertEqual(png[:8], b"\x89PNG\r\n\x1a\n")
        width, height = struct.unpack(">II", png[16:24])
        self.assertEqual((width, height), (1470, 904))
        self.assertIn("bilinear interpolation", desktop.lower())
        self.assertIn('include_bytes!("../assets/wallpaper.rgb")', desktop)

    def test_timezone_accepts_compact_offset_without_colon(self) -> None:
        clock = (ROOT / "src" / "clock.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn("bytes.len() == 5", clock)
        self.assertIn("+HHMM|-HHMM", main)
        self.assertIn("TIMEZONE +0300", readme)

    def test_version_metadata_is_consistent_for_release_027(self) -> None:
        cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        package = (ROOT / "package_release.py").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn('version = "0.2.7"', cargo)
        self.assertIn('VERSION = "0.2.7"', package)
        self.assertIn("Current version: `0.2.7`", readme)

    def test_only_core_markdown_docs_remain_in_source_tree(self) -> None:
        # setup.py downloads third-party tools into generated build/ and tools/
        # directories. Their upstream README/3RDPARTY files are not project docs.
        generated = {"build", "tools", "target", ".git", "__pycache__"}
        docs = {
            path.relative_to(ROOT).as_posix()
            for path in ROOT.rglob("*.md")
            if not generated.intersection(path.relative_to(ROOT).parts[:-1])
        }
        self.assertEqual(docs, {"README.md", "README.ru.md", "CHANGELOG.md"})

    def test_shell_history_and_tab_completion_are_wired_into_kernel(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("COMMAND_HISTORY_CAPACITY: usize = 16", main)
        self.assertIn("0x48 => Some(KeyboardKey::HistoryUp)", main)
        self.assertIn("0x50 => Some(KeyboardKey::HistoryDown)", main)
        self.assertIn("0x0F => Some(KeyboardKey::Tab)", main)
        self.assertIn("fn complete_input(", main)
        self.assertIn("users::may_access_path(candidate_str)", main)
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn("Up/Down", readme)
        self.assertIn("Tab completion", readme)

    def test_account_subsystems_are_wired_into_kernel(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("mod crypto;", main)
        self.assertIn("mod users;", main)
        self.assertIn('"USERADD" => command_user_add', main)
        self.assertIn('"LOGIN" => command_login', main)
        self.assertTrue((ROOT / "src" / "users.rs").is_file())
        self.assertTrue((ROOT / "src" / "crypto.rs").is_file())

    def test_graphical_login_manager_first_run_and_session_controls_are_wired(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        users = (ROOT / "src" / "users.rs").read_text(encoding="utf-8")
        self.assertIn("login_manager(&active_framebuffer, mouse_ready)", desktop)
        self.assertIn("fn first_run_setup(", desktop)
        self.assertIn("fn draw_user_picker(", desktop)
        self.assertIn("LIVE-USER", desktop)
        self.assertIn("fn lock_screen(", desktop)
        self.assertIn("users::home_path(&mut home_buffer)", desktop)
        self.assertIn("path[..length].copy_from_slice(&home.as_bytes()[..length])", desktop)
        self.assertIn("pub fn verify_current_password(", users)
        self.assertIn('owner.eq_ignore_ascii_case("live")', users)
        self.assertIn('ensure_home("live")?;', users)
        self.assertIn("first administrator account created and signed in", desktop)

    def test_login_manager_enables_keyboard_interrupts_before_first_run(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        start = desktop.index("pub(super) fn run(")
        login_call = desktop.index("login_manager(&active_framebuffer, mouse_ready)", start)
        sti_call = desktop.index("interrupts::enable_interrupts();", start)
        self.assertLess(sti_call, login_call)
        self.assertIn("keyboard scancodes reach keyboard_poll_key() during first-run setup", desktop)

    def test_first_run_setup_draws_mouse_and_text_cursors(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        setup_start = desktop.index("fn first_run_setup(")
        setup_end = desktop.index("fn lock_screen(", setup_start)
        setup = desktop[setup_start:setup_end]
        self.assertIn("pointer.after_repaint(fb);", setup)
        self.assertIn("pointer.poll(fb);", setup)
        draw_start = desktop.index("fn draw_first_run(")
        draw_end = desktop.index("fn is_login_character(", draw_start)
        draw = desktop[draw_start:draw_end]
        self.assertIn("let caret_x = x + 36 + show.len() * 6;", draw)
        self.assertIn("crate::fill_rect(fb, caret_x, caret_y, 2, 9", draw)
        self.assertIn("let caret_x = x + 36 + masked.len() * 6;", desktop)
        self.assertIn("pub fn poll_mouse_packet()", (ROOT / "src" / "interrupts.rs").read_text(encoding="utf-8"))

    def test_login_manager_repaints_only_on_input_changes(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        start = desktop.index("fn login_manager(")
        end = desktop.index("fn first_run_setup(", start)
        login = desktop[start:end]
        self.assertIn("let mut repaint = true;", login)
        self.assertIn("if repaint {", login)
        self.assertIn("PIT wakeups must not redraw the full screen", login)

    def test_shell_line_editor_controls_are_wired(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        for feature in ("CursorLeft", "CursorRight", "CursorHome", "CursorEnd", "Delete", "ClearLine", "Cancel"):
            self.assertIn(f"KeyboardKey::{feature}", main)
        self.assertIn("fn redraw_input(", main)
        self.assertIn("let cursor_height = (7 * self.scale).min(self.line_height);", main)
        self.assertNotIn("self.line_height.saturating_sub(3);", main)

    def test_disk_fsck_df_and_health_are_wired(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        diskfs = (ROOT / "src" / "diskfs.rs").read_text(encoding="utf-8")
        self.assertIn('"FSCK" =>', main)
        self.assertIn('"DF" =>', main)
        self.assertIn('"HEALTH" =>', main)
        self.assertIn("pub fn check_disk()", diskfs)
        self.assertIn("OVERLAPPING FILE EXTENTS ON DISK", diskfs)

    def test_sysinfo_keeps_neofetch_style_and_health_dashboard(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn('sysinfo_row(console, "XX              XX", "XAVIEROS 0.2.7")', main)
        show_start = main.index("fn show_sysinfo(")
        show_end = main.index("fn ", show_start + 3)
        show = main[show_start:show_end]
        self.assertIn('sysinfo_prefix(console, "     XX    XX     "); console.write("UPTIME: "); write_uptime(console); console.write_line("");', show)
        self.assertIn('sysinfo_prefix(console, "    XX      XX    "); console.write("DISPLAY: ");', show)
        self.assertIn('sysinfo_prefix(console, "                  "); console.write("HEAP: ");', show)
        self.assertIn('sysinfo_prefix(console, "                  "); console.write("DISK: ");', show)
        self.assertIn('sysinfo_row(console, "                  ", "SCHEDULER: PRIORITY COOPERATIVE")', show)
        self.assertIn('sysinfo_row(console, "                  ", "SHELL: XAVIER CONSOLE")', show)
        for fact in ("CPU VENDOR:", "DISPLAY:", "USER:", "UPTIME:", "PMM:", "HEAP:", "DISK:"):
            self.assertIn(fact, main)
        self.assertIn("neofetch-style `SYSINFO`", readme)
        self.assertIn('"HEALTH" => show_health', main)

    def test_network_driver_and_qemu_nic_are_wired(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        run = (ROOT / "run.py").read_text(encoding="utf-8")
        self.assertIn("mod net;", main)
        self.assertIn('"NET" | "NETINFO" => show_network(console)', main)
        self.assertIn('"PING" => {', main)
        for feature in ("probe_e1000", "REG_RDBAL", "REG_TDBAL", "resolve_mac", "resolve_hostname", "pub fn ping"):
            self.assertIn(feature, net)
        # PCI BAR addresses are not necessarily covered by Limine's RAM HHDM mappings.
        # Explicitly map the E1000 register window before the first volatile MMIO read/write.
        self.assertIn("pub fn map_mmio_region(physical_start: u64, length: u64)", (ROOT / "src" / "memory.rs").read_text(encoding="utf-8"))
        map_call = net.index("memory::map_mmio_region(bar_address, 0x6000)")
        pointer_translation = net.index("memory::physical_to_virtual(bar_address)")
        first_mmio_write = net.index("mmio_write(mmio_ptr, REG_IMC, u32::MAX)")
        self.assertLess(map_call, pointer_translation)
        self.assertLess(pointer_translation, first_mmio_write)
        self.assertIn('command.extend(["-device", "e1000,netdev=xvnet0"])', run)
        self.assertIn('command.extend(["-device", "virtio-net-pci,netdev=xvnet0,disable-legacy=on,disable-modern=off"])', run)

    def test_sysinfo_uptime_and_display_are_separate_rows(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        start = main.index("fn show_sysinfo(")
        end = main.index("fn ", start + 3)
        show = main[start:end]
        uptime = show.index('write_uptime(console); console.write_line("");')
        display = show.index('console.write("DISPLAY: ")')
        self.assertLess(uptime, display)
        self.assertIn('VERSION: 0.2.7', main)
        self.assertIn('RENDERER V3: AA + GLASS + DIRTY TILES', main)

    def test_fsck_scans_without_writing(self) -> None:
        diskfs = (ROOT / "src" / "diskfs.rs").read_text(encoding="utf-8")
        start = diskfs.index("pub fn check_disk()")
        end = diskfs.index("pub fn format()", start)
        check_body = diskfs[start:end]
        self.assertIn("ata::read_sector", check_body)
        self.assertNotIn("ata::write_sector", check_body)
        self.assertIn("FSCK` is a read-only metadata check", (ROOT / "README.md").read_text(encoding="utf-8"))

    def test_fsck_and_df_document_their_safety_boundary(self) -> None:
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn("does not repair", readme)
        self.assertIn("FSCK` is a read-only metadata check", readme)
        self.assertIn("DF", readme)

    def test_account_auth_is_throttled_and_weak_salt_fallback_removed(self) -> None:
        users = (ROOT / "src" / "users.rs").read_text(encoding="utf-8")
        run_script = (ROOT / "run.py").read_text(encoding="utf-8")
        self.assertIn("FAILED_LOGIN_LIMIT: u8 = 3", users)
        self.assertIn("LOGIN_LOCKOUT_TICKS", users)
        self.assertIn("pub fn secure_salt_available()", users)
        self.assertNotIn("rdtsc", users.lower())
        self.assertIn('"-cpu", "max"', run_script)


    def test_ping_polish_uses_real_headers_precise_timing_and_bounds(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("PING <IPV4 ADDRESS OR HOSTNAME> [COUNT 1-8]", main)
        self.assertIn("PING STATS: SENT=", main)
        self.assertIn("net::resolve_target(target)", main)
        self.assertIn("net::ping_address(address, sequence as u16)", main)
        self.assertIn("pub rtt_microseconds: Option<u64>", net)
        self.assertIn("fn tsc_frequency_hz() -> Option<u64>", net)
        self.assertIn("ttl: ip.ttl", net)
        self.assertIn("quoted_echo_matches(icmp_packet, address, sequence)", net)
        self.assertIn("destination host is unreachable", net)
        self.assertIn("request timed out after 3 seconds", net)

    def test_ping_timing_never_claims_zero_ms_from_coarse_pit(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("<10 MS (PIT RESOLUTION)", main)
        self.assertIn("elapsed_ticks: u64", net)
        self.assertNotIn("elapsed_ms: elapsed", net)

    def test_dhcp_client_and_static_fallback_are_wired(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn('"DHCP" =>', main)
        self.assertIn("pub fn acquire_dhcp()", net)
        self.assertIn("make_dhcp_message(1, xid, mac, None, None)", net)
        self.assertIn("make_dhcp_message(3, xid, mac, Some(offer.your_ip), Some(server))", net)
        self.assertIn("CONFIG_DHCP.store(1, Ordering::Release)", net)
        self.assertIn("Saved network mode is DHCP; lease request deferred", main)
        self.assertIn("let network_settings = config::current();", main)

    def test_ntp_and_wall_clock_commands_are_wired(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        clock = (ROOT / "src" / "clock.rs").read_text(encoding="utf-8")
        self.assertIn("mod clock;", main)
        self.assertIn('"NTP" =>', main)
        self.assertIn('"DATE" => show_clock_date(console)', main)
        self.assertIn('"TIME" => show_clock_time(console)', main)
        self.assertIn('"DATETIME" => show_datetime(console)', main)
        self.assertIn('"TIMEZONE" =>', main)
        self.assertIn("pub fn ntp_query(server_name: &str)", net)
        self.assertIn("pub fn synchronize(server: &str)", clock)
        self.assertIn("fn read_stable_rtc()", clock)
        self.assertIn("manual fixed UTC offset", (ROOT / "README.md").read_text(encoding="utf-8"))

    def test_qemu_rtc_uses_utc_and_network_version_is_consistent(self) -> None:
        run = (ROOT / "run.py").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn('"-rtc", "base=utc"', run)
        self.assertIn('version = "0.2.7"', (ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertIn('VERSION = "0.2.7"', (ROOT / "package_release.py").read_text(encoding="utf-8"))
        self.assertIn("DHCP client", readme)
        self.assertIn("UDP NTP client", readme)


    def test_tcp_http_client_is_bounded_and_documents_tls_limit(self) -> None:
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("pub fn http_get(url: &str, output: &mut [u8])", net)
        self.assertIn("fn parse_http_url(url: &str)", net)
        self.assertIn("fn parse_tcp_view", net)
        self.assertIn("tcp_checksum_ipv4", net)
        self.assertIn("network_timeout_ticks()", net)
        self.assertIn("pub fn set_timeout_seconds", net)
        self.assertIn('"HTTPGET" =>', main)
        self.assertIn("HTTPS/TLS IS NOT IMPLEMENTED", main)

    def test_network_diagnostics_and_packet_counters_are_wired(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        for command in ('"NETSTAT" =>', '"NETCHECK" =>'):
            self.assertIn(command, main)
        for field in ("TX_FRAME_COUNT", "RX_FRAME_COUNT", "TX_ERROR_COUNT", "RX_DROP_COUNT"):
            self.assertIn(field, net)
        self.assertIn("pub fn check_gateway()", net)
        self.assertIn("pub fn check_dns()", net)
        self.assertIn("NETCHECK: ALL CHECKS PASSED", main)

    def test_http_url_parser_rejects_https_bad_ports_and_userinfo(self) -> None:
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn('"only plain HTTP is supported; HTTPS/TLS is not implemented"', net)
        self.assertIn("authority.contains('@')", net)
        self.assertIn('port == 0 || port > u16::MAX as u32', net)
        self.assertIn('path.len() > 384', net)

    def test_ipv4_fragmented_packets_are_rejected(self) -> None:
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("fragment_field & 0x3FFF != 0", net)
        self.assertIn("We do not reassemble fragmented IPv4 datagrams", net)

    def test_ntp_retries_transient_failures_and_validates_timestamps(self) -> None:
        clock = (ROOT / "src" / "clock.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("Retry once for transient packet loss/timeouts", clock)
        self.assertIn("transmit_seconds < receive_seconds", net)
        self.assertIn("NTP server returned an invalid timestamp", net)

    def test_version_017_includes_fetch_and_release_metadata(self) -> None:
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        release = (ROOT / "package_release.py").read_text(encoding="utf-8")
        cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        self.assertIn("HTTPGET", readme)
        self.assertIn("NETSTAT", readme)
        self.assertIn("Current version: `0.2.7`", readme)
        self.assertIn('VERSION = "0.2.7"', release)
        self.assertIn('version = "0.2.7"', cargo)


    def test_relative_redirect_path_uses_byte_slice_for_request_buffer(self) -> None:
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("append_bytes(output, &mut used, path[..directory_end].as_bytes())?;", net)
        self.assertNotIn("append_bytes(output, &mut used, &path[..directory_end])?;", net)

    def test_http_017_retries_redirects_and_safe_body_decoding_are_wired(self) -> None:
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("const HTTP_MAX_REDIRECTS: usize = 3", net)
        self.assertIn("const TCP_SYN_RETRIES: usize = 3", net)
        self.assertIn("const TCP_DATA_RETRIES: usize = 2", net)
        self.assertIn("TCP_RETRANSMIT_COUNT.fetch_add(1, Ordering::Relaxed)", net)
        self.assertIn("fn decode_chunked_body(body: &mut [u8])", net)
        self.assertIn("fn parse_content_length_header", net)
        self.assertIn("duplicate HTTP Content-Length headers are rejected", net)
        self.assertIn("HTTP response contains both Transfer-Encoding and Content-Length", net)
        self.assertIn("HTTP redirect limit exceeded", net)

    def test_relative_redirect_path_is_converted_to_bytes_before_append(self) -> None:
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("path[..directory_end].as_bytes()", net)
        self.assertNotIn("append_bytes(output, &mut used, &path[..directory_end])?", net)

    def test_fetch_is_bounded_user_scoped_and_never_saves_partial_responses(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn('"FETCH" =>', main)
        self.assertIn("const FETCH_RESPONSE_CAPACITY: usize = 16 * 1024", main)
        fetch_start = main.index('"FETCH" =>')
        fetch_end = main.index('"DHCP" =>', fetch_start)
        fetch = main[fetch_start:fetch_end]
        self.assertIn("vfs::disk_path(destination).is_none()", fetch)
        self.assertIn("users::may_access_path(destination)", fetch)
        self.assertIn("Ok(info) if info.truncated", fetch)
        self.assertLess(fetch.index("Ok(info) if info.truncated"), fetch.index("vfs::write_file(temporary_path, body)"))
        self.assertIn("200..300", fetch)

    def test_netstat_reports_http_and_tcp_retry_counters(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        for field in ("tcp_retransmits", "http_requests", "http_successes", "http_failures", "http_response_bytes"):
            self.assertIn(field, net)
        for label in ("TCP RETRANSMITS:", "HTTP REQUESTS:", "HTTP SUCCEEDED:", "HTTP FAILED:", "HTTP RESPONSE BYTES:"):
            self.assertIn(label, main)


    def test_persistent_configuration_is_wired_and_checksummed(self) -> None:
        config = (ROOT / "src" / "config.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        self.assertIn("XVCFG018", config)
        self.assertIn("CONFIG.A", config)
        self.assertIn("CONFIG.B", config)
        self.assertIn("fn checksum32", config)
        self.assertIn('"CONFIG" | "SETTINGS" => command_config', main)
        self.assertIn("CONFIG SET TIMEZONE", main)
        self.assertIn("CONFIG SET NETWORK", (ROOT / "README.md").read_text(encoding="utf-8"))
        self.assertIn("pub fn set_timeout_seconds", net)

    def test_fetch_commits_only_complete_payload_via_temp_rename(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        diskfs = (ROOT / "src" / "diskfs.rs").read_text(encoding="utf-8")
        vfs = (ROOT / "src" / "vfs.rs").read_text(encoding="utf-8")
        self.assertIn(".XVRFETCH.TMP", main)
        fetch_start = main.index('"FETCH" =>')
        fetch_end = main.index('"DHCP" =>', fetch_start)
        fetch = main[fetch_start:fetch_end]
        self.assertIn("if info.body_offset <= body_end && body_end <= response.len()", fetch)
        self.assertIn("vfs::write_file(temporary_path, body)", fetch)
        self.assertIn("vfs::rename_file(temporary_path, destination)", fetch)
        self.assertIn("DESTINATION ALREADY EXISTS; REFUSING TO OVERWRITE", diskfs)
        self.assertIn("pub fn rename_file(from: &str, to: &str)", vfs)

    def test_all_disk_paths_reject_traversal_before_privilege_shortcut(self) -> None:
        users = (ROOT / "src" / "users.rs").read_text(encoding="utf-8")
        validation = users.index("path.split('/').any(|part| part == \".\" || part == \"..\")")
        disk_shortcut = users.index('if vfs::disk_path(path).is_none() { return true; }', validation)
        self.assertLess(validation, disk_shortcut)

    def test_report_and_compact_configuration_docs_are_present(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn('"REPORT" => command_report', main)
        self.assertIn('"CONFIG" | "SETTINGS" => command_config', main)
        self.assertIn("REPORT SAVE", readme)
        self.assertIn("HTTPS/TLS", readme)

    def test_shell_does_not_override_saved_static_network_mode(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        start = main.index("fn run_console_window(")
        end = main.index("fn redraw_input(", start)
        console = main[start:end]
        self.assertIn("let network_settings = config::current();", console)
        self.assertIn("if network_settings.use_dhcp", console)
        self.assertNotIn("net::acquire_dhcp()", console)

    def test_desktop_window_updates_render_in_place_without_underlay_flash(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        start = desktop.index("fn render_window_only(")
        end = desktop.index("fn save_window_backdrop(", start)
        render_window = desktop[start:end]
        self.assertIn("draw_app_window", render_window)
        restore = render_window.index("restore_window_backdrop(fb)")
        save = render_window.index("save_window_backdrop(fb)")
        blur = render_window.index("graphics::blur_rect", save)
        draw = render_window.index("draw_app_window", blur)
        self.assertLess(restore, save)
        self.assertLess(save, blur)
        self.assertLess(blur, draw)

    def test_system_menu_redraw_is_scoped_to_its_cached_overlay(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        run_start = desktop.index("pub(super) fn run(")
        run_end = desktop.index("fn open_login_manager_after_session_end(", run_start)
        run = desktop[run_start:run_end]
        self.assertIn("let menu_overlay_only =", run)
        self.assertIn("restore_system_menu_backdrop(&active_framebuffer)", run)
        self.assertIn("save_system_menu_backdrop(&active_framebuffer)", run)
        self.assertIn("if system_menu_before_input && !state.system_menu_open", run)
        self.assertIn("before saving the window underlay", run)

    def test_periodic_desktop_refresh_is_minute_scoped_and_skips_network(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        run_start = desktop.index("pub(super) fn run(")
        run_end = desktop.index("fn open_login_manager_after_session_end(", run_start)
        run = desktop[run_start:run_end]
        refresh_setup = run[run.index("let mut last_dynamic_minute"):run.index("if let Some(packet) = interrupts::poll_mouse_packet()") ]
        self.assertIn("timer_ticks() / 6_000", refresh_setup)
        self.assertIn("state.open_window == Some(APP_CLOCK)", refresh_setup)
        self.assertNotIn("APP_NETWORK", refresh_setup)
        self.assertIn("refresh_clock_live_text(&active_framebuffer)", run)
        self.assertIn("draw_menu_clock(&active_framebuffer", run)

    def test_terminal_appends_rows_and_detects_visible_scroll(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        start = main.index("    fn render_pending(&mut self)")
        end = main.index("    fn render_completed_line(", start)
        render_pending = main[start:end]
        self.assertIn("rendered_first_line", render_pending)
        self.assertIn("rendered_scroll_generation", render_pending)
        self.assertIn("self.render_line_at(line_index, first_line)", render_pending)
        self.assertIn("self.render();", render_pending)
        self.assertIn("console.render_pending();", main)

    def test_terminal_clear_forces_a_full_repaint_before_incremental_render(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        console_start = main.index("struct Console {")
        console_end = main.index("fn is_x_logo_line(", console_start)
        console = main[console_start:console_end]
        self.assertIn("full_repaint_pending: bool", console)
        clear_start = console.index("    fn clear(&mut self)")
        clear_end = console.index("    fn write(&mut self", clear_start)
        clear = console[clear_start:clear_end]
        self.assertIn("self.full_repaint_pending = true;", clear)
        render_start = console.index("    fn render(&mut self)")
        render_end = console.index("    // Append-only command output", render_start)
        render = console[render_start:render_end]
        self.assertIn("self.full_repaint_pending = false;", render)
        pending_start = console.index("    fn render_pending(&mut self)")
        pending_end = console.index("    fn render_completed_line(", pending_start)
        pending = console[pending_start:pending_end]
        self.assertIn("if self.full_repaint_pending", pending)
        self.assertLess(pending.index("if self.full_repaint_pending"), pending.index("let first_line"))
        self.assertIn('"CLEAR" => console.clear()', main)
        self.assertIn("console.render_pending();", main)

    def test_wallpaper_and_opaque_cursor_use_fast_pixel_paths(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        cursor_start = desktop.index("fn blend_cursor_pixel(")
        cursor_end = desktop.index("fn unpack_channel(", cursor_start)
        cursor = desktop[cursor_start:cursor_end]
        self.assertIn("if alpha == 255", cursor)
        self.assertIn("core::ptr::write_volatile(row.add(x), crate::rgb(fb, red, green, blue))", cursor)

    def test_update_check_is_not_claimed_without_https_tls(self) -> None:
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn("Automatic GitHub release checking is not implemented yet", readme)
        self.assertIn("HTTPS/TLS support is required", readme)



    def test_v024_kernel_modules_are_wired_into_boot(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("mod sync;", main)
        self.assertIn("mod vm;", main)
        self.assertIn("mod klog;", main)
        self.assertIn("match vm::initialize()", main)
        self.assertIn('"VMSTAT" => show_vmstat(console)', main)
        self.assertIn('"SCHEDSTAT" => show_scheduler_stats(console)', main)
        self.assertIn('"KLOG" => show_kernel_log(console)', main)
        self.assertIn('"KERNEL" => show_kernel_status(console)', main)

    def test_irq_safe_spinlock_is_used_by_heap_and_pmm(self) -> None:
        sync = (ROOT / "src" / "sync.rs").read_text(encoding="utf-8")
        heap = (ROOT / "src" / "heap.rs").read_text(encoding="utf-8")
        memory = (ROOT / "src" / "memory.rs").read_text(encoding="utf-8")
        self.assertIn("pub struct SpinLock<T>", sync)
        self.assertIn("disable_local_interrupts()", sync)
        self.assertIn('core::arch::asm!("sti"', sync)
        self.assertIn("lock: SpinLock<()>", heap)
        self.assertIn("self.lock.lock()", heap)
        self.assertIn("static PMM_LOCK: SpinLock<()> = SpinLock::new(())", memory)
        self.assertIn("pub fn free_contiguous_pages(", memory)

    def test_scheduler_supports_dynamic_kernel_thread_stacks_and_sleep(self) -> None:
        task = (ROOT / "src" / "task.rs").read_text(encoding="utf-8")
        self.assertIn("const MAX_TASKS: usize = 16", task)
        self.assertIn("const STACK_PAGES: usize = 4", task)
        self.assertIn("pub fn create_with_priority(", task)
        self.assertIn("pub fn sleep_ticks(", task)
        self.assertIn("pub fn block_current(", task)
        self.assertIn("pub fn wake(task_id: u32)", task)
        self.assertIn("fn reap_zombies()", task)
        self.assertIn("free_contiguous_pages(physical, STACK_PAGES)", task)
        self.assertIn("pub fn detailed_stats()", task)
        self.assertIn("pub fn self_test()", task)
        self.assertIn("PIT ticks wake sleepers but do not", task)

    def test_irq_spinlock_guard_is_cpu_local(self) -> None:
        sync = (ROOT / "src" / "sync.rs").read_text(encoding="utf-8")
        self.assertIn("use core::marker::PhantomData;", sync)
        self.assertIn("_cpu_local: PhantomData<*mut ()>", sync)
        self.assertIn("restore_local_interrupts(self.restore_interrupts)", sync)
        self.assertIn("SPINLOCK DID NOT DISABLE LOCAL INTERRUPTS", sync)
        self.assertIn("SPINLOCK DID NOT RESTORE THE PREVIOUS INTERRUPT STATE", sync)

    def test_scheduler_ages_long_waiting_ready_tasks(self) -> None:
        task = (ROOT / "src" / "task.rs").read_text(encoding="utf-8")
        self.assertIn("PRIORITY_AGING_INTERVAL_TICKS: u64 = 25", task)
        self.assertIn("fn effective_priority(task: &Task, now: u64) -> u8", task)
        self.assertIn("effective_priority(&task, now)", task)
        self.assertIn("task.ready_since = now", task)
        self.assertIn("PRIORITY AGING DID NOT PROMOTE A LONG-WAITING TASK", task)

    def test_task_list_reports_priority_and_all_terminal_states_are_checked(self) -> None:
        task = (ROOT / "src" / "task.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("FnMut(u32, &'static str, &'static str, u8, u8, u64)", task)
        self.assertIn("visit(task.id, task.name, state, task.priority, effective_priority(task, now), task.switches)", task)
        self.assertIn('console.write(" PRIORITY=")', main)
        self.assertIn('console.write(" EFFECTIVE=")', main)
        self.assertIn("stats.ready + stats.running + stats.blocked + stats.sleeping + stats.zombie", task)
        self.assertIn("SCHEDULER SELF-TEST REQUIRES NO ACTIVE TASKS", task)

    def test_vmm_mapping_does_not_widen_parent_permissions(self) -> None:
        vm = (ROOT / "src" / "vm.rs").read_text(encoding="utf-8")
        self.assertIn("PHYSICAL ADDRESS ZERO IS RESERVED BY THIS KERNEL", vm)
        self.assertIn("PARENT PAGE-TABLE ENTRY IS READ-ONLY", vm)
        self.assertIn("PARENT PAGE-TABLE ENTRY DISABLES EXECUTION", vm)
        self.assertIn("FIVE-LEVEL PAGING IS ENABLED", vm)
        self.assertIn("CR4.PGE IS NOT ENABLED", vm)
        self.assertIn("Never widen an existing parent entry", vm)
        self.assertIn("free_page(child_physical)", vm)

    def test_pmm_docs_describe_irq_safe_metadata_and_single_cpu_scope(self) -> None:
        memory = (ROOT / "src" / "memory.rs").read_text(encoding="utf-8")
        self.assertIn("PMM bitmap operations are serialized by an IRQ-safe spinlock", memory)
        self.assertIn("SMP bring-up and TLB coordination are not", memory)

    def test_vmm_walks_active_tables_and_maps_supervisor_pages(self) -> None:
        vm = (ROOT / "src" / "vm.rs").read_text(encoding="utf-8")
        self.assertIn("pub fn translate(virtual_address: u64)", vm)
        self.assertIn("pub fn map_page(", vm)
        self.assertIn("pub fn unmap_page(", vm)
        self.assertIn("PDPT_LARGE_MASK", vm)
        self.assertIn("PD_LARGE_MASK", vm)
        self.assertIn("invalidate_page(virtual_address)", vm)
        self.assertIn("pub fn self_test()", vm)
        self.assertIn("Separate process address spaces", vm)

    def test_kernel_event_log_is_fixed_capacity_and_non_allocating(self) -> None:
        klog = (ROOT / "src" / "klog.rs").read_text(encoding="utf-8")
        self.assertIn("pub const CAPACITY: usize = 64", klog)
        self.assertIn("message: &'static str", klog)
        self.assertIn("pub fn snapshot(", klog)
        self.assertNotIn("alloc::", klog)
        self.assertNotIn("Vec<", klog)

    def test_kernel_event_log_writer_uses_a_local_index_for_mutable_entry_access(self) -> None:
        klog = (ROOT / "src" / "klog.rs").read_text(encoding="utf-8")
        self.assertIn("let next = buffer.next;", klog)
        self.assertIn("buffer.entries[next] = LogEntry", klog)
        self.assertIn("buffer.next = (next + 1) % CAPACITY;", klog)
        self.assertNotIn("buffer.entries[buffer.next] =", klog)

    def test_v025_documentation_states_kernel_limitations(self) -> None:
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
        self.assertIn("Current version: `0.2.7`", readme)
        self.assertIn("Kernel threads", readme)
        self.assertIn("CPU-bound thread that never yields can stall other threads", readme)
        self.assertIn("## 0.2.4 — Kernel Foundations", changelog)
        self.assertIn("SMP TLB shootdowns are not implemented", changelog)


    def test_renderer_v2_uses_backbuffer_dirty_tiles_and_volatile_front_writes(self) -> None:
        graphics = (ROOT / "src" / "graphics.rs").read_text(encoding="utf-8")
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("static mut BACKBUFFER: [u32; PIXELS]", graphics)
        self.assertIn("pub const TILE_SIZE: usize = 32", graphics)
        self.assertIn("pub fn mark_rect(", graphics)
        self.assertIn("pub fn present()", graphics)
        self.assertIn("let pixel = *source.add(x);", graphics)
        self.assertIn("write_volatile(destination.add(x), pixel)", graphics)
        self.assertIn("crate::graphics::mark_rect(fb, left, top, right - left, bottom - top)", desktop)
        self.assertIn("graphics::present();", main)

    def test_renderer_clips_dirty_regions_to_subframebuffer_bounds(self) -> None:
        graphics = (ROOT / "src" / "graphics.rs").read_text(encoding="utf-8")
        self.assertIn("let local_right = x.saturating_add(width).min(fb.width as usize);", graphics)
        self.assertIn("let local_bottom = y.saturating_add(height).min(fb.height as usize);", graphics)
        self.assertIn("Clip against the view before translating it into desktop coordinates.", graphics)

    def test_renderer_batches_text_dirty_marking(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        start = main.index("fn draw_text(")
        end = main.index("// Compact 5x7 bitmap font", start)
        draw_text = main[start:end]
        self.assertIn("fill_rect_pixels(fb, px, py, scale, scale, color, backbuffer);", draw_text)
        self.assertIn("graphics::mark_rect(fb, x, y, text_width, text_height);", draw_text)
        self.assertNotIn("fill_rect(fb, px, py", draw_text)

    def test_pci_bus_manager_is_shared_by_nic_and_shell(self) -> None:
        pci = (ROOT / "src" / "pci.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("const CONFIG_ADDRESS: u16 = 0x0CF8", pci)
        self.assertIn("const CONFIG_DATA: u16 = 0x0CFC", pci)
        self.assertIn("const MAX_DEVICES: usize = 128", pci)
        self.assertIn("pub fn bar_info(", pci)
        self.assertIn("pub fn find(vendor_id: u16, device_id: u16)", pci)
        self.assertIn("pci::get(index)", net)
        self.assertIn("pci::stats().devices", net)
        self.assertIn('"PCI" | "DEVICES" => show_pci_devices(console)', main)
        self.assertIn('"DRIVERS" => show_driver_status(console)', main)

    def test_modern_virtio_block_is_default_and_ata_remains_selectable(self) -> None:
        run = (ROOT / "run.py").read_text(encoding="utf-8")
        virtio = (ROOT / "src" / "virtio_blk.rs").read_text(encoding="utf-8")
        ata = (ROOT / "src" / "ata.rs").read_text(encoding="utf-8")
        self.assertIn('"virtio-blk-pci,drive=xvblk0,disable-legacy=on,disable-modern=off"', run)
        self.assertIn('parser.add_argument("--ata-disk"', run)
        self.assertIn("VIRTIO_BLK_MODERN: u16 = 0x1042", virtio)
        self.assertIn("FEATURE_VERSION_1", virtio)
        self.assertIn("VirtqDescriptor", virtio)
        self.assertIn("pub fn read_sector", virtio)
        self.assertIn("pub fn write_sector", virtio)
        self.assertIn("if crate::virtio_blk::is_ready()", ata)
        self.assertIn("ATA PIO PRIMARY MASTER", ata)

    def test_virtio_capability_parser_rejects_malformed_lists(self) -> None:
        virtio = (ROOT / "src" / "virtio_blk.rs").read_text(encoding="utf-8")
        self.assertIn("PCI CAPABILITY POINTER IS NOT DWORD-ALIGNED", virtio)
        self.assertIn("PCI CAPABILITY NEXT POINTER IS NOT DWORD-ALIGNED", virtio)
        self.assertIn("PCI CAPABILITY LIST CONTAINS A LOOP", virtio)
        self.assertIn("VENDOR PCI CAPABILITY HAS AN INVALID LENGTH", virtio)
        self.assertIn("PCI CAPABILITY LIST DID NOT TERMINATE WITHIN 48 ENTRIES", virtio)
        self.assertIn("NOTIFY CAPABILITY OFFSET IS NOT 2-BYTE-ALIGNED", virtio)
        self.assertIn("NOTIFY MULTIPLIER IS NOT ZERO OR AN EVEN POWER OF TWO", virtio)
        self.assertIn("DEVICE CONFIG OFFSET IS NOT 4-BYTE-ALIGNED", virtio)
        self.assertIn("!notify_multiplier.is_power_of_two()", virtio)

    def test_virtio_notify_multiplier_is_bound_before_validation_and_use(self) -> None:
        virtio = (ROOT / "src" / "virtio_blk.rs").read_text(encoding="utf-8")
        declaration = virtio.index("let notify_multiplier = caps.notify_multiplier;")
        validation = virtio.index("if notify_multiplier != 0")
        notification_use = virtio.index("checked_mul(notify_multiplier)")
        self.assertLess(declaration, validation)
        self.assertLess(validation, notification_use)
        self.assertEqual(virtio.count("let notify_multiplier = caps.notify_multiplier;"), 1)

    def test_device_manager_is_a_desktop_app_with_paged_hex_bdf_inventory(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        readme_ru = (ROOT / "README.ru.md").read_text(encoding="utf-8")
        self.assertIn("const APP_DEVICES: usize = 6", desktop)
        self.assertIn('"DEVICES"', desktop)
        self.assertIn("fn draw_devices_panel(", desktop)
        self.assertIn("push_hex_byte(&mut bdf", desktop)
        self.assertIn("state.devices_page.saturating_add(1).min(last_page)", desktop)
        self.assertIn("Device Manager", readme)
        self.assertIn("`D` Device Manager", readme)
        self.assertIn("Device Manager", readme_ru)

    def test_v025_release_notes_are_current_release_only_and_changelog_is_cumulative(self) -> None:
        changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertTrue(changelog.startswith("# Changelog\n\n## 0.2.7 — Renderer V3 & Heap Hardening Update"))
        self.assertIn("## 0.2.4 — Kernel Foundations", changelog)
        self.assertIn("Release Notes describe only the current release", readme)


    def test_v027_rust_build_fixes_for_apic_casts_and_virtio_net_mmio(self) -> None:
        apic = (ROOT / "src" / "apic.rs").read_text(encoding="utf-8")
        virtio = (ROOT / "src" / "virtio_net.rs").read_text(encoding="utf-8")
        self.assertIn("(unsafe { read_volatile(rsdp.add(20).cast::<u32>()) }) as usize", apic)
        self.assertIn("(unsafe { read_volatile(entry_pointer.cast::<u32>()) }) as u64", apic)
        self.assertIn("mmio_read_u8(state.common as *mut u8, 0x15)", virtio)
        self.assertIn("mmio_read_u16(status_ptr as *mut u8, 6)", virtio)
        self.assertIn("mmio_write_u16(rx_notify, 0, 0)", virtio)
        self.assertNotIn("mmio_write_u16(rx_notify, 0);", virtio)

    def test_v027_virtio_network_state_uses_spinlock_not_mutable_static_references(self) -> None:
        virtio = (ROOT / "src" / "virtio_net.rs").read_text(encoding="utf-8")
        self.assertIn("use crate::sync::SpinLock;", virtio)
        self.assertIn("static STATE: SpinLock<DriverState>", virtio)
        self.assertNotIn("static mut STATE", virtio)
        self.assertNotIn("&mut STATE", virtio)
        self.assertIn("let mut state = STATE.lock();", virtio)

    def test_v027_virtio_tx_releases_irq_safe_state_lock_before_device_poll(self) -> None:
        driver = (ROOT / "src" / "virtio_net.rs").read_text(encoding="utf-8")
        tx = driver.split("pub fn transmit_frame", 1)[1].split("pub fn receive_frame", 1)[0]
        self.assertIn("let mut state = STATE.lock();", tx)
        self.assertIn("drop(state);", tx)
        notify = tx.index("write_volatile(tx_notify as *mut u16, 1)")
        self.assertLess(notify, tx.index("let mut spins = 0usize;", notify))

    def test_v027_virtio_network_modern_transport_and_generic_stack(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        net = (ROOT / "src" / "net.rs").read_text(encoding="utf-8")
        driver = (ROOT / "src" / "virtio_net.rs").read_text(encoding="utf-8")
        launcher = (ROOT / "run.py").read_text(encoding="utf-8")
        self.assertIn("mod virtio_net;", main)
        self.assertIn("const VIRTIO_NET_MODERN: u16 = 0x1041", driver)
        self.assertIn("pub fn transmit_frame", driver)
        self.assertIn("pub fn receive_frame", driver)
        self.assertIn("const QUEUE_SIZE: u16 = 8", driver)
        self.assertIn("ACTIVE_BACKEND.store(BACKEND_VIRTIO", net)
        self.assertIn("virtio_net::transmit_frame(frame)", net)
        self.assertIn("virtio_net::receive_frame(output)", net)
        self.assertIn("--e1000-net", launcher)
        self.assertIn("virtio-net-pci", launcher)

    def test_v027_acpi_apic_routes_are_validated_before_enable_and_pic_fallback_remains(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        apic = (ROOT / "src" / "apic.rs").read_text(encoding="utf-8")
        interrupts = (ROOT / "src" / "interrupts.rs").read_text(encoding="utf-8")
        self.assertIn("RSDP_REQUEST_ID", apic)
        self.assertIn("fn find_madt(", apic)
        self.assertIn("fn parse_madt(", apic)
        self.assertIn("ACPI ROOT TABLE CHECKSUM FAILED", apic)
        self.assertIn("ACPI MADT I/O APIC GSI RANGES OVERLAP", apic)
        self.assertIn("fn validate_gsi(", apic)
        self.assertIn("redirections > 120", apic)
        self.assertIn("validate_gsi(&madt, timer_gsi", apic)
        self.assertIn("APIC_MODE.store(true", interrupts)
        self.assertIn("LEGACY PIC + PIT", interrupts)
        self.assertIn('drivers::DriverState::Unsupported', main)

    def test_v027_limine_base_revision4_maps_acpi_and_uses_rsdp_hhdm_pointer_once(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        apic = (ROOT / "src" / "apic.rs").read_text(encoding="utf-8")
        memory = (ROOT / "src" / "memory.rs").read_text(encoding="utf-8")
        self.assertIn("    4,", main[main.index("static mut LIMINE_BASE_REVISION"):main.index("static mut LIMINE_BASE_REVISION") + 240])
        self.assertIn("pub(crate) fn limine_base_revision() -> Option<u64>", main)
        self.assertIn("if base_revision < 4", apic)
        self.assertIn("let rsdp = rsdp_address;", apic)
        self.assertIn("hhdm_virtual_to_physical(rsdp_address as u64)", apic)
        self.assertNotIn("physical_to_virtual(rsdp_physical)", apic)
        self.assertIn("pub fn hhdm_virtual_to_physical(virtual_address: u64)", memory)
        self.assertIn("ACPI reclaimable/NVS tables", apic)

    def test_v027_static_driver_registry_exposes_real_backend_states(self) -> None:
        registry = (ROOT / "src" / "drivers" / "mod.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("pub enum DriverState", registry)
        for state in ("Discovered", "Initializing", "Active", "Failed", "Unsupported"):
            self.assertIn(state, registry)
        self.assertIn("static REGISTRY: SpinLock<Registry>", registry)
        self.assertIn('name: "VIRTIO NETWORK"', registry)
        self.assertIn('name: "XAPIC / IOAPIC"', registry)
        self.assertIn('drivers::set_state("VIRTIO NETWORK", drivers::DriverState::Initializing)', main)
        self.assertIn('drivers::set_state("VIRTIO NETWORK", drivers::DriverState::Active)', main)
        self.assertIn('console.write_line("REGISTRY IS STATIC: NO HOTPLUG, MODULE LOADER OR DRIVER UNLOAD.")', main)

    def test_v027_deferred_io_is_bounded_and_idle_serviced_not_misrepresented_as_dma_async(self) -> None:
        io = (ROOT / "src" / "async_io.rs").read_text(encoding="utf-8")
        interrupts = (ROOT / "src" / "interrupts.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("const REQUEST_COUNT: usize = 8", io)
        self.assertIn("pub fn submit_read", io)
        self.assertIn("pub fn submit_write", io)
        self.assertIn("pub fn take_result", io)
        self.assertIn("pub fn poll() -> bool", io)
        self.assertIn("crate::async_io::has_pending()", interrupts)
        self.assertIn("crate::async_io::poll()", interrupts)
        self.assertIn('"IOREAD" => command_async_read', main)
        self.assertIn('"IOPOLL" => command_async_poll', main)
        self.assertIn("DEVICE TRANSACTIONS STILL USE SYNCHRONOUS POLLING", main)

    def test_v027_network_and_interrupt_monitors_are_desktop_apps(self) -> None:
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        self.assertIn("const APP_NETMON: usize = 7", desktop)
        self.assertIn("const APP_IRQMON: usize = 8", desktop)
        self.assertIn('"NET MON", "IRQ MON"', desktop)
        self.assertIn("draw_network_monitor_panel", desktop)
        self.assertIn("draw_interrupt_monitor_panel", desktop)
        self.assertIn("b'M' =>", desktop)
        self.assertIn("b'I' =>", desktop)
        self.assertIn("monitor_tick = interrupts::timer_ticks() / 10", desktop)
        self.assertIn('"NETINFO" => show_network(console)', main)
        self.assertIn('"IRQSTAT" => show_irq_stats(console)', main)
        self.assertIn('"APICINFO" => show_apic_info(console)', main)

    def test_v027_dhcp_is_deferred_until_after_first_desktop_frame(self) -> None:
        main = (ROOT / "src" / "main.rs").read_text(encoding="utf-8")
        desktop = (ROOT / "src" / "desktop.rs").read_text(encoding="utf-8")
        startup_network = main.split('drivers::set_state("VIRTIO NETWORK", drivers::DriverState::Initializing)', 1)[1]
        self.assertIn("lease request deferred until the desktop is visible", startup_network)
        self.assertNotIn("net::acquire_dhcp()", startup_network.split("if !framebuffer_is_supported", 1)[0])
        run_body = desktop.split("pub(super) fn run(", 1)[1]
        first_present = run_body.index("crate::graphics::present();")
        dhcp_call = run_body.index("net::acquire_dhcp()")
        self.assertLess(first_present, dhcp_call)
        self.assertIn("interrupts::enable_interrupts();", run_body[:first_present])
        self.assertIn("Desktop first frame presented. Requesting DHCP lease...", run_body)

    def test_v027_release_metadata_and_current_only_release_notes(self) -> None:
        cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        package = (ROOT / "package_release.py").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        readme_ru = (ROOT / "README.ru.md").read_text(encoding="utf-8")
        changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
        self.assertIn('version = "0.2.7"', cargo)
        self.assertIn('VERSION = "0.2.7"', package)
        self.assertIn("Current version: `0.2.7`", readme)
        self.assertIn("Текущая версия: `0.2.7`", readme_ru)
        self.assertIn("Status-0.2.7%20Pre--release", readme)
        self.assertIn("Status-0.2.7%20Pre--release", readme_ru)
        self.assertTrue(changelog.startswith("# Changelog\n\n## 0.2.7 — Renderer V3 & Heap Hardening Update"))
        self.assertIn("## 0.2.5 — Graphics & Hardware Update", changelog)
        self.assertIn("Release Notes describe only the current release", readme)



if __name__ == "__main__":
    unittest.main(verbosity=2)
