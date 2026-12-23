import { Form } from "react-bootstrap";

export default function ACLCell({ entity, permissions, initial, onChange }) {
    if (!permissions) {
        return null;
    }

    const toggle = (key) => {
        onChange(entity, { ...permissions, [key]: !permissions[key] }, initial);
    };

    return (
        <Form className="d-flex flex-column gap-1">
            {Object.entries(permissions).map(([permission, enabled]) => (
                <Form.Check
                    key={permission}
                    type="checkbox"
                    label={permission}
                    checked={enabled}
                    onChange={() => toggle(permission)}
                />
            ))}
        </Form>
    );
}
