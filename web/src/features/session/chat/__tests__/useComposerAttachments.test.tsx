import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { clearComposerDrafts } from "../composerDraft";
import { useComposerAttachments } from "../useComposerAttachments";

vi.mock("../imageCompression", () => ({
  compressImageForUpload: vi.fn(async (file: File) => ({
    blob: new Blob([new Uint8Array(file.size)], { type: "image/webp" }),
    mimeType: "image/webp",
    width: 100,
    height: 100,
    byteSize: file.size,
  })),
  ImageCompressionError: class extends Error {},
}));

function makeFile(name: string, type: string, size = 1024): File {
  return new File([new Uint8Array(size)], name, { type });
}

beforeEach(() => {
  vi.stubGlobal("URL", {
    ...URL,
    createObjectURL: vi.fn(() => "blob://mock"),
    revokeObjectURL: vi.fn(),
  });
});

describe("useComposerAttachments", () => {
  it("accepts up to 4 valid images and surfaces an error past the cap", async () => {
    const { result } = renderHook(() => useComposerAttachments());
    await act(async () => {
      await result.current.addFiles([
        makeFile("a.png", "image/png"),
        makeFile("b.png", "image/png"),
        makeFile("c.png", "image/png"),
        makeFile("d.png", "image/png"),
      ]);
    });
    expect(result.current.attachments).toHaveLength(4);

    await act(async () => {
      await result.current.addFiles([makeFile("e.png", "image/png")]);
    });
    expect(result.current.attachments).toHaveLength(4);
    expect(result.current.error).toMatch(/max/);
  });

  it("rejects unsupported mime types", async () => {
    const { result } = renderHook(() => useComposerAttachments());
    await act(async () => {
      await result.current.addFiles([makeFile("x.svg", "image/svg+xml")]);
    });
    expect(result.current.attachments).toHaveLength(0);
    expect(result.current.error).toMatch(/unsupported/);
  });

  it("accepts a HEIC image, as iOS does, because it is re-encoded before upload", async () => {
    const { result } = renderHook(() => useComposerAttachments());
    await act(async () => {
      await result.current.addFiles([makeFile("IMG_0001.heic", "image/heic")]);
    });
    expect(result.current.error).toBeNull();
    expect(result.current.attachments).toHaveLength(1);
    expect(result.current.attachments[0].mimeType).toBe("image/webp");
  });

  it("rejects items still over the byte cap after compression", async () => {
    const { compressImageForUpload } = await import("../imageCompression");
    (compressImageForUpload as ReturnType<typeof vi.fn>).mockResolvedValueOnce({
      blob: new Blob([new Uint8Array(3 * 1024 * 1024)], { type: "image/webp" }),
      mimeType: "image/webp",
      width: 4000,
      height: 4000,
      byteSize: 3 * 1024 * 1024,
    });
    const { result } = renderHook(() => useComposerAttachments());
    await act(async () => {
      await result.current.addFiles([makeFile("big.png", "image/png", 4 * 1024 * 1024)]);
    });
    expect(result.current.attachments).toHaveLength(0);
    expect(result.current.error).toMatch(/2 MB/);
  });

  it("removes one and clears all", async () => {
    const { result } = renderHook(() => useComposerAttachments());
    await act(async () => {
      await result.current.addFiles([
        makeFile("a.png", "image/png"),
        makeFile("b.png", "image/png"),
      ]);
    });
    const firstId = result.current.attachments[0].clientId;
    act(() => result.current.removeAttachment(firstId));
    expect(result.current.attachments).toHaveLength(1);

    act(() => result.current.clear());
    expect(result.current.attachments).toHaveLength(0);
    expect(URL.revokeObjectURL).toHaveBeenCalled();
  });

  describe("kept per session across a remount", () => {
    beforeEach(() => clearComposerDrafts());

    it("brings back unsent images when the session's composer mounts again", async () => {
      const first = renderHook(() => useComposerAttachments("sess-a"));
      await act(async () => {
        await first.result.current.addFiles([makeFile("shot.png", "image/png")]);
      });
      expect(first.result.current.attachments).toHaveLength(1);
      first.unmount();

      const again = renderHook(() => useComposerAttachments("sess-a"));
      expect(again.result.current.attachments.map((a) => a.filename)).toEqual(["shot.png"]);

      // Another session starts empty.
      const other = renderHook(() => useComposerAttachments("sess-b"));
      expect(other.result.current.attachments).toEqual([]);
    });

    it("forgets them once they are sent (cleared)", async () => {
      const first = renderHook(() => useComposerAttachments("sess-a"));
      await act(async () => {
        await first.result.current.addFiles([makeFile("shot.png", "image/png")]);
      });
      act(() => first.result.current.clear());
      first.unmount();
      expect(renderHook(() => useComposerAttachments("sess-a")).result.current.attachments).toEqual([]);
    });

    it("keeps nothing while a queued message is being edited", async () => {
      const first = renderHook(() => useComposerAttachments("sess-a", false));
      await act(async () => {
        await first.result.current.addFiles([makeFile("shot.png", "image/png")]);
      });
      first.unmount();
      expect(renderHook(() => useComposerAttachments("sess-a")).result.current.attachments).toEqual([]);
    });

    it("drops them on sign-out", async () => {
      const first = renderHook(() => useComposerAttachments("sess-a"));
      await act(async () => {
        await first.result.current.addFiles([makeFile("shot.png", "image/png")]);
      });
      first.unmount();
      clearComposerDrafts();
      expect(renderHook(() => useComposerAttachments("sess-a")).result.current.attachments).toEqual([]);
    });
  });
});
