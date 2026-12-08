import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { StatusStrip } from "./StatusStrip";

describe("StatusStrip — work in progress", () => {
  it("offers Cancel on a phase that can be cancelled", () => {
    const onCancel = vi.fn();
    render(
      <StatusStrip content={{ kind: "phase", label: "Exporting clip 2/5", progress: 0.4, onCancel }} />,
    );
    expect(screen.getByText("Exporting clip 2/5")).toBeInTheDocument();
    fireEvent.click(screen.getByText("Cancel"));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("has no Cancel where there is nothing to cancel", () => {
    render(<StatusStrip content={{ kind: "phase", label: "Reading file metadata…" }} />);
    expect(screen.queryByText("Cancel")).not.toBeInTheDocument();
  });
});
