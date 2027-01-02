import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import LogViewer from "./LogViewer";

it("keeps the reader's offset until they scroll to the bottom", () => {
  const { rerender } = render(<LogViewer content="old logs" />);
  const output = screen.getByLabelText("Log output");
  let height = 400;
  let top = 100;
  Object.defineProperties(output, {
    clientHeight: { value: 100 },
    scrollHeight: { get: () => height },
    scrollTop: {
      get: () => top,
      set: (value) => { top = Math.min(value, height - 100); },
    },
  });

  fireEvent.scroll(output);
  height += 100;
  rerender(<LogViewer content="more logs" />);
  expect(output.scrollTop).toBe(100);

  output.scrollTop = 400;
  fireEvent.scroll(output);
  height += 100;
  rerender(<LogViewer content="newest logs" />);
  expect(output.scrollTop).toBe(500);
});

it("keeps a surviving line anchored through tail trimming and temporary filters", () => {
  const { rerender } = render(<LogViewer content={"old\nread me\nnext\nlast"} />);
  const output = screen.getByLabelText("Log output");
  let top = 0;
  Object.defineProperties(output, {
    clientHeight: { value: 20 },
    scrollHeight: { get: () => output.children.length * 20 },
    scrollTop: {
      get: () => top,
      set: (value) => { top = Math.min(value, output.scrollHeight - 20); },
    },
  });
  const offset = vi.spyOn(HTMLElement.prototype, "offsetTop", "get").mockImplementation(function () {
    return Array.from(output.children).indexOf(this) * 20;
  });
  const height = vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(20);
  try {
    output.scrollTop = 23;
    fireEvent.scroll(output);
    rerender(<LogViewer content={"read me\nnext\nlast\nnew"} />);
    expect(output.scrollTop).toBe(3);
    rerender(<LogViewer content="last" />);
    expect(output.scrollTop).toBe(0);
    fireEvent.scroll(output);
    rerender(<LogViewer content={"read me\nnext\nlast\nnew"} />);
    expect(output.scrollTop).toBe(3);
  } finally {
    offset.mockRestore();
    height.mockRestore();
  }
});
