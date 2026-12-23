import { Button, Container, Spinner, Table, Form } from "react-bootstrap";
import { useEffect, useMemo, useState } from "react";
import { useUsers } from "../hooks/user/useUsers.js";
import UserLine from "../components/user/UserLine.jsx";
import UserModal from "../components/user/UserModal.jsx";
import { useTranslation } from "../hooks/i18n/useTranslation.js";

export default function UsersList() {
    const { list, loadAll, loading, deleteUser, changeUserRole } = useUsers();
    const [showModal, setShowModal] = useState(false);
    const [selectedUser, setSelectedUser] = useState(null);
    const [search, setSearch] = useState("");
    const { t } = useTranslation();

    useEffect(() => {
        loadAll();
    }, [loadAll]);

    const openCreate = () => {
        setSelectedUser(null);
        setShowModal(true);
    };

    const changePassword = (user) => {
        setSelectedUser(user);
        setShowModal(true);
    };

    const handleDelete = async (username) => {
        if (!window.confirm(t("users.confirmDelete", { username }))) return;
        try {
            await deleteUser(username);
        } catch {
            return;
        }
        loadAll();
    };

    const handleRoleChange = async (username, role) => {
        await changeUserRole(username, role);
        loadAll();
    };

    const filteredUsers = useMemo(() => {
        if (!search.trim()) return list;
        const q = search.toLowerCase();
        return list.filter((u) => u.username.toLowerCase().includes(q));
    }, [list, search]);

    if (loading) {
        return (
            <Container className="py-5 text-center">
                <Spinner animation="border" />
            </Container>
        );
    }

    return (
        <Container fluid className="py-4 entity-types-layout">
            <div className="d-flex justify-content-between align-items-center gap-3 mb-4">
                <Button size="sm" className="text-nowrap" onClick={openCreate}>
                    {t("users.create")}
                </Button>

                <Form.Control
                    placeholder={t("common.searchUser")}
                    value={search}
                    onChange={(e) => setSearch(e.target.value)}
                    className="users-search-input"
                />
            </div>

            <div className="users-table-scroll">
                <Table className="users-table align-middle mb-0">
                    <thead>
                    <tr>
                        <th>{t("common.username")}</th>
                        <th>{t("common.role")}</th>
                        <th>{t("common.actions")}</th>
                    </tr>
                    </thead>
                    <tbody>
                    {filteredUsers.map((user) => (
                        <UserLine
                            key={user.username}
                            user={user}
                            onChangePassword={changePassword}
                            onDeleted={() => handleDelete(user.username)}
                            onChangeRole={handleRoleChange}
                        />
                    ))}
                    </tbody>
                </Table>
            </div>

            <UserModal
                showModal={showModal}
                user={selectedUser}
                onHide={() => setShowModal(false)}
                onSaved={loadAll}
            />
        </Container>
    );
}
