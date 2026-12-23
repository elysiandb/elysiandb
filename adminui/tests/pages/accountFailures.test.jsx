import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import ACLList from "../../src/pages/ACLList.jsx";
import UsersList from "../../src/pages/UsersList.jsx";
import en from "../../src/i18n/locales/en.json";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const ROUTES = {
    "GET /api/security/user": { users: [{ username: "carl", role: "user" }] },
    "GET /api/entity/types/name": { entities: ["articles"] },
    "GET /api/acl/carl": [{ entity: "articles", permissions: { read: true } }],
};

async function rowOf(name) {
    return within((await screen.findByRole("cell", { name })).closest("tr"));
}

describe("the sentence of the server", () => {
    const reason = "the account could not be read: nothing was deleted, check the disk and try again, or restore a backup";
    const answer = (status) => () => new Response(JSON.stringify({ error: reason }), { status });

    it("is shown under the failure when a deletion is answered with 503", async () => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        mockApi({ ...ROUTES, "DELETE /api/security/user/carl": answer(503) });
        renderWithProviders(<UsersList />);

        await user.click((await rowOf("carl")).getByRole("button", { name: "Delete" }));

        const failure = await screen.findByText(en.users.deleteFailed);
        expect(failure.nextElementSibling).toHaveTextContent(reason);
        expect(screen.getByRole("cell", { name: "carl" })).toBeInTheDocument();
    });

    it.each([["users", UsersList], ["rights", ACLList]])(
        "is shown when the accounts of the %s page cannot be listed",
        async (_, Page) => {
            mockApi({ ...ROUTES, "GET /api/security/user": answer(503) });
            renderWithProviders(<Page />);

            expect(await screen.findByText(reason)).toBeInTheDocument();
        }
    );
});
