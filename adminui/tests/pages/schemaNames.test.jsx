import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import EntityTypesList from "../../src/pages/EntityTypesList.jsx";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const MESSAGE = "This name cannot be managed from the interface: nothing was changed. The documentation explains this limit.";

const types = (...ids) => ({ entities: ids.map((id) => JSON.stringify({ id, _manual: true })) });

const schema = (id) => ({ id, _manual: true, fields: {} });

describe("the schema page", () => {
    it("sends no request at all when asked to create book#y", async () => {
        const user = userEvent.setup();
        const fetchMock = mockApi({
            "GET /api/entity/types": types("articles"),
            "GET /api/articles/schema": schema("articles"),
            "POST /api/book": {},
        });
        const { container } = renderWithProviders(<EntityTypesList />);
        await screen.findByRole("button", { name: "Drop Entity Type" });
        await user.click(container.querySelector(".create-entity-type-button"));
        const dialog = await screen.findByRole("dialog");
        await user.type(within(dialog).getByPlaceholderText("Entity name"), "book#y");
        const before = fetchMock.mock.calls.length;

        await user.click(within(dialog).getByRole("button", { name: "Create" }));

        expect(fetchMock.mock.calls.slice(before)).toEqual([]);
        expect(screen.getByText(MESSAGE)).toBeInTheDocument();
        expect(screen.getByRole("dialog")).toBeInTheDocument();
    });

    it("opens with book#x first and lets the other types be used", async () => {
        const user = userEvent.setup();
        mockApi({
            "GET /api/entity/types": types("book#x", "articles"),
            "GET /api/book": [],
            "GET /api/articles/schema": schema("articles"),
        });
        renderWithProviders(<EntityTypesList />);

        expect(await screen.findByText(MESSAGE)).toBeInTheDocument();
        expect(screen.queryByRole("button", { name: "Drop Entity Type" })).not.toBeInTheDocument();

        await user.click(screen.getByText("articles"));

        expect(await screen.findByText("articles (manual)")).toBeInTheDocument();
        expect(screen.getByRole("button", { name: "Drop Entity Type" })).toBeInTheDocument();
    });
});
