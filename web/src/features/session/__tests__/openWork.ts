import { fireEvent } from "@testing-library/react";

/** Open every closed work row, so a test can look at the rows inside. */
export function openWork(root: ParentNode = document): void {
  for (const head of root.querySelectorAll('[data-row-kind="work"] > [aria-expanded="false"]')) fireEvent.click(head);
}
