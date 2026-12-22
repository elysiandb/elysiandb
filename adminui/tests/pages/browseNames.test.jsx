import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import EntitiesBrowser from "../../src/pages/EntitiesBrowser.jsx";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const MESSAGE = "This name cannot be managed from the interface: nothing was changed. The documentation explains this limit.";

const IDS = ["1", "2", "3", "#1", "?1", ".", "1#2"];

async function deleteDocument(id) {
    const user = userEvent.setup();
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const fetchMock = mockApi({
        "GET /api/entity/types": { entities: [JSON.stringify({ id: "book", _manual: false })] },
        "POST /api/query": IDS.map((each) => ({ id: each })),
    });
    renderWithProviders(<EntitiesBrowser />);
    const buttons = await screen.findAllByRole("button", { name: "Delete" });
    const before = fetchMock.mock.calls.length;

    await user.click(buttons[IDS.indexOf(id)]);

    return { requests: fetchMock.mock.calls.slice(before) };
}

describe("the browse page", () => {
    it.each(["#1", "?1", ".", "1#2"])("deletes nothing and says so for the document %s", async (id) => {
        const { requests } = await deleteDocument(id);

        expect(requests).toEqual([]);
        expect([...document.querySelectorAll(".toast-item")].map((toast) => toast.textContent)).toEqual([MESSAGE]);
        expect(screen.getAllByRole("button", { name: "Delete" })).toHaveLength(IDS.length);
    });
});
