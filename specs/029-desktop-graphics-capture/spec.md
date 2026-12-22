# Windows Graphics Capture for full desktops

Some Windows hosts show washed-out colors in full-desktop sharing while the same app looks correct in app-window sharing. Allow the Windows console host to use Windows Graphics Capture for complete displays so the affected host can compare both capture methods with the same viewer and encoding.

- `topvnc --serve --graphics-capture` selects Windows Graphics Capture for monitor capture. The host reports the selection and surfaces capture failures through its existing status. An unavailable API or inaccessible desktop never results in a silent switch to Desktop Duplication.
- Initial connection, display switching, app-window sharing and return to full desktop reuse existing host behavior. Monitor capture keeps incremental copies when Windows reports changed regions and uses the captured cursor.
- Capture pauses while the normal input desktop is unavailable. The Windows service and hosts started without the flag continue to use Desktop Duplication.
- Compare opaque RGB patches across app-window capture and both full-desktop backends on a live Windows desktop. Verify the affected office PC separately before claiming that its mismatch is resolved.
