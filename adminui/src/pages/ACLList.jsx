import {
    Button,
    Card,
    Col,
    Container,
    ListGroup,
    Row,
    Form,
    Spinner
} from "react-bootstrap";
import { useEffect, useMemo, useState } from "react";
import { useUsers } from "../hooks/user/useUsers.js";
import { useEntityTypes } from "../hooks/entity/useEntityTypes.js";
import ACLTable from "../components/acl/ACLTable.jsx";
import { useACL } from "../hooks/acl/useACL.js";
import { useToast } from "../hooks/notification/useToast.js";
import { useTranslation } from "../hooks/i18n/useTranslation.js";
import { useAccountRefusal } from "../hooks/notification/useAccountRefusal.js";
import { aclAddress, UnmanageableNameError } from "../utils/address.js";

const PERMISSIONS = [
    "read",
    "create",
    "update",
    "delete",
    "owning_read",
    "owning_write",
    "owning_update",
    "owning_delete",
];

export default function ACLList() {
    const { list: users, loadAll: loadUsers, loading: loadingUsers } = useUsers();
    const { list: entities, loadAllNames: loadEntities, loading: loadingEntities } = useEntityTypes();
    const { updateACL, restoreACL } = useACL();
    const { show } = useToast();
    const { t } = useTranslation();
    const refusedAccount = useAccountRefusal();

    const [pending, setPending] = useState({});
    const [selectedUser, setSelectedUser] = useState(null);
    const [searchUser, setSearchUser] = useState("");
    const [searchEntity, setSearchEntity] = useState("");
    const [reloadKey, setReloadKey] = useState(0);

    useEffect(() => {
        loadUsers();
        loadEntities();
    }, [loadUsers, loadEntities]);

    const filteredUsers = useMemo(() => {
        if (!searchUser.trim()) return users;
        const q = searchUser.toLowerCase();
        return users.filter(u => u.username.toLowerCase().includes(q));
    }, [users, searchUser]);

    const filteredEntities = useMemo(() => {
        if (!entities?.entities) return [];
        if (!searchEntity.trim()) return entities.entities;
        const q = searchEntity.toLowerCase();
        return entities.entities.filter(e => e.toLowerCase().includes(q));
    }, [entities, searchEntity]);

    useEffect(() => {
        if (filteredUsers.length && !selectedUser) {
            setSelectedUser(filteredUsers[0].username);
        }
    }, [filteredUsers, selectedUser]);

    const selectedIsShown = filteredUsers.some(u => u.username === selectedUser);
    const shownChanges = Object.entries(pending).filter(([entity]) => filteredEntities.includes(entity));
    const forget = (names) => setPending(prev => Object.fromEntries(
        Object.entries(prev).filter(([entity]) => !names.includes(entity))
    ));
    const showRefusedTypes = (types) => show("error", t("acl.refusedTypes", {
        username: selectedUser,
        account: encodeURIComponent(selectedUser),
        types: types.join(", "),
    }), 15000);
    const applyToTypes = async (types, apply) => {
        aclAddress(selectedUser);
        const refusedTypes = [];

        try {
            for (const type of types) {
                try {
                    await apply(type);
                } catch (err) {
                    if (!(err instanceof UnmanageableNameError)) {
                        throw err;
                    }
                    refusedTypes.push(type);
                }
            }
        } finally {
            if (refusedTypes.length) {
                showRefusedTypes(refusedTypes);
            }
        }

        return refusedTypes;
    };

    if (loadingUsers || loadingEntities) {
        return (
            <Container className="py-5 text-center">
                <Spinner animation="border" />
            </Container>
        );
    }

    return (
        <Container fluid className="py-4 entity-types-layout">
            <Row className="g-4">
                <Col xs={12} md={4} lg={3}>
                    <Card className="entity-sidebar">
                        <Card.Header className="text-warning fw-bold">
                            {t("common.users")}
                        </Card.Header>

                        <Form.Control
                            placeholder={t("common.searchUser")}
                            value={searchUser}
                            onChange={(e) => setSearchUser(e.target.value)}
                            className="user-sidebar-search"
                        />

                        <ListGroup variant="flush">
                            {filteredUsers.map(user => (
                                <ListGroup.Item
                                    key={user.username}
                                    onClick={() => {
                                        setSelectedUser(user.username);
                                        setPending({});
                                        setReloadKey(v => v + 1);
                                    }}
                                    className={
                                        "entity-list-item" +
                                        (selectedUser === user.username ? " selected" : "")
                                    }
                                >
                                    {user.username} ({user.role})
                                </ListGroup.Item>
                            ))}
                        </ListGroup>
                    </Card>
                </Col>

                <Col xs={12} md={8} lg={9}>
                    {selectedIsShown && (
                        <>
                            <Row className="align-items-center mb-3">
                                <Col>
                                    <Form.Control
                                        placeholder={t("acl.searchEntity")}
                                        value={searchEntity}
                                        onChange={(e) => setSearchEntity(e.target.value)}
                                        className="entity-table-search"
                                    />
                                </Col>
                                <Col xs="auto" className="d-flex gap-2">
                                    <Button
                                        variant="primary"
                                        disabled={!shownChanges.length}
                                        onClick={async () => {
                                            try {
                                                const types = shownChanges.map(([entity]) => entity);
                                                const refusedTypes = await applyToTypes(
                                                    types,
                                                    (entity) => updateACL(entity, selectedUser, pending[entity])
                                                );

                                                if (!refusedTypes.length) {
                                                    show(
                                                        "success",
                                                        t("acl.updated", { username: selectedUser, count: types.length })
                                                    );
                                                }

                                                forget(types.filter((type) => !refusedTypes.includes(type)));
                                                setReloadKey(v => v + 1);
                                            } catch (err) {
                                                if (!refusedAccount(err, selectedUser)) {
                                                    show(
                                                        "error",
                                                        t("acl.updateFailed", { username: selectedUser })
                                                    );
                                                }
                                            }
                                        }}
                                    >
                                        {t("acl.update")}
                                    </Button>
                                    <Button
                                        variant="secondary"
                                        onClick={async () => {
                                            if (!window.confirm(t("acl.confirmRestore", { username: selectedUser }))) {
                                                return;
                                            }

                                            try {
                                                const refusedTypes = await applyToTypes(
                                                    filteredEntities,
                                                    (entity) => restoreACL(entity, selectedUser)
                                                );

                                                if (!refusedTypes.length) {
                                                    show(
                                                        "success",
                                                        t("acl.restored", { username: selectedUser })
                                                    );
                                                }

                                                forget(filteredEntities.filter((type) => !refusedTypes.includes(type)));
                                                setReloadKey(v => v + 1);
                                            } catch (err) {
                                                if (!refusedAccount(err, selectedUser)) {
                                                    show(
                                                        "error",
                                                        t("acl.restoreFailed", { username: selectedUser })
                                                    );
                                                }
                                            }
                                        }}
                                    >
                                        {t("acl.restore")}
                                    </Button>
                                </Col>
                            </Row>

                            <div className="acl-table-scroll mb-4">
                                <ACLTable
                                    key={reloadKey}
                                    username={selectedUser}
                                    entities={filteredEntities}
                                    changes={pending}
                                    onUpdate={setPending}
                                />
                            </div>

                            <Card>
                                <Card.Header className="text-warning fw-bold">
                                    {t("acl.overview")}
                                </Card.Header>
                                <Card.Body className="text-dim">
                                    <Row className="g-3">
                                        {PERMISSIONS.map(permission => (
                                            <Col md={6} key={permission}>
                                                <strong className="text-info">{permission}</strong>
                                                <div>{t(`acl.permissions.${permission}`)}</div>
                                            </Col>
                                        ))}
                                    </Row>
                                </Card.Body>
                            </Card>
                        </>
                    )}
                </Col>
            </Row>
        </Container>
    );
}
