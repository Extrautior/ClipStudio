# Clip Studio editing interactions

Clip Studio is a native Windows Operate surface for turning a recording into a clip. A user can start with trim and share, then reveal more editing tools when the clip needs them. The transport is attached to the preview, the timeline spans the workspace, and the inspector follows the current task.

## Reference patterns

- Medal's Quick Trimmer combines reviewing, trimming, removing audio and creating a link. Its Advanced Editor pairs clip edges with trim and its scrubber with split. NoiseToggle uses that short path and keeps its own gap-closing and draft behavior. [Medal Quick Trimmer](https://support.medal.tv/support/solutions/articles/48001170449) · [Medal trim, split and duplicate](https://support.medal.tv/support/solutions/articles/48001211535-how-to-trim-split-and-duplicate-clips)
- Medal's text bar defines when text appears, and a box in the video preview defines how it is placed. Medal exposes individual source volumes in its Advanced Editor. NoiseToggle applies the same timeline and preview affordances to text and blur, with individual audition and gain available beside the video timeline. [Medal text](https://support.medal.tv/support/solutions/articles/48001191385-how-to-add-text-to-your-clips) · [Medal multitrack audio](https://support.medal.tv/support/solutions/articles/48001220541-multi-track-recording)
- Clipchamp exposes text and audio properties after a clip is selected. It uses timeline edges for text duration and a percentage relative to 100% for edited volume. NoiseToggle uses one contextual inspector and shows the same gain value beside the waveform and in the mixer. [Clipchamp editing guide](https://support.microsoft.com/en-us/clipchamp/how-to-edit-a-video-in-clipchamp) · [Clipchamp text](https://support.microsoft.com/en-us/clipchamp/how-to-add-text-and-titles-to-a-video) · [Clipchamp volume](https://support.microsoft.com/en-us/clipchamp/how-to-change-the-volume-of-a-video-or-audio-clip)
- Shotcut documents a visible waveform gain line, vertical drag and a double-click reset. NoiseToggle uses a dedicated vertical hit area over the linked track, with a live percentage readout and a reset to original volume. [Shotcut timeline gain](https://forum.shotcut.org/t/timeline-adjust-clip-gain-volume/49236/1) · [Shotcut release notes](https://shotcut.org/download/releasenotes/)

## Workspace and gesture contract

| Target | Action | Feedback |
|---|---|---|
| Ruler or playhead | Click to seek. Drag to scrub. | Playhead and transport time follow edited project time. |
| Video clip | Select the body, drag to reorder, or trim from an edge. | Selection outline, trim handles and a timing indicator. |
| Text or blur block | Select the body, drag to move, or resize either edge. | Labeled blocks, stacked rows where necessary and a matching inspector. |
| Selected object in preview | Drag the body to move or a handle to resize. | Live preview with a selection outline. |
| Linked audio track | Drag the gain line vertically, or use the track controls. | Edited gain applies to the clip and export. Solo temporarily auditions a source. |

Handle hit areas take precedence at the edges. Each drag owns its gesture through release, and a committed edit creates one undo entry. Compact transport uses action labels for assistive technology and tooltips, while its visible icon follows playback. Secondary precision controls show timecode and sit behind a disclosure. Zoom anchors at the pointer or playhead and Fit shows the full cut.

Text, blur and the playhead use edited project time. Linked video and audio settings move together. Splitting leaves effect timing intact. Trim and ripple delete remove the corresponding effect coverage. Reorder follows the retained footage and may divide one effect across multiple blocks. Track names come from recording metadata or a numbered Audio label. Where the recording explicitly identifies one master and several source stems, the default uses the master, and the mixer lets users audition or choose the stems.

Use the deepest matte surface for video, a slightly raised neutral for controls, blue for the current selection and primary action, and muted lane colors to distinguish video, text, blur and audio. Keep labels beside the controls they describe and surface tooltips with keyboard shortcuts where available. At narrow window sizes, maintain the timeline's shared ruler and let the inspector scroll.
