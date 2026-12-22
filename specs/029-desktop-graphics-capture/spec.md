# Windows Graphics Capture for full desktops

Some Windows hosts show washed-out colors in full-desktop sharing while the same app looks correct in app-window sharing. Allow the Windows console host to use Windows Graphics Capture for complete displays so the affected host can compare both capture methods with the same viewer and encoding.

- `topvnc --serve --graphics-capture` selects Windows Graphics Capture for monitor capture. The host reports the selection and surfaces capture failures through its existing status. An unavailable API or inaccessible desktop never results in a silent switch to Desktop Duplication.
- The interactive host automatically selects Windows Graphics Capture for outputs actively using HDR10 when the API is available. The choice is made per monitor when capture starts. HDR10 desktops are still sent as SDR frames.
- Initial connection, display switching, app-window sharing and return to full desktop reuse existing host behavior. Monitor capture keeps incremental copies when Windows reports changed regions and uses the captured cursor.
- Capture pauses while the normal input desktop is unavailable. The Windows service continues to use Desktop Duplication so it can follow the secure desktop.
- Compare opaque RGB patches across app-window capture and both full-desktop backends on a live Windows desktop. The affected office PC reported HDR10 output and Desktop Duplication returned `#d2d2d2` for `#808080` and `#ffffff` for `#e0e0e0`. Windows Graphics Capture returned the original colors in both modes.
