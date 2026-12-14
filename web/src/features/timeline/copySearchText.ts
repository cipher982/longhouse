import { toast } from "react-hot-toast";
import { copyToClipboard } from "@/shared/lib/clipboard";

export async function copySearchText(value: string) {
  if (await copyToClipboard(value)) toast.success("Copied to clipboard");
  else toast.error("Could not copy. Select the text and copy it manually.");
}
