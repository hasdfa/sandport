import { Input } from '@cloudflare/kumo/components/input';
import { LayerDialog } from '@cloudflare/kumo/components/layer-dialog';
import { Text } from '@cloudflare/kumo/components/text';
import { useId, useState, type ReactNode } from 'react';

export function Confirm({
  open,
  title,
  children,
  confirmLabel,
  danger,
  busy,
  requireText,
  onConfirm,
  onClose,
}: {
  open: boolean;
  title: string;
  children: ReactNode;
  confirmLabel: string;
  danger?: boolean;
  busy?: boolean;
  requireText?: string;
  onConfirm: () => void;
  onClose: () => void;
}) {
  const formId = useId();
  const [typed, setTyped] = useState('');
  if (!open && typed) setTyped('');
  const blocked = requireText !== undefined && typed !== requireText;
  return (
    <LayerDialog.Root
      open={open}
      dismissDisabled={busy}
      onOpenChange={(next) => {
        if (!next) onClose();
      }}
    >
      <LayerDialog.Content size="sm" verticalAlign="center">
        <LayerDialog.Title>{title}</LayerDialog.Title>
        <LayerDialog.Body>
          <form
            id={formId}
            className="flex flex-col gap-4 wrap-anywhere"
            onSubmit={(e) => {
              e.preventDefault();
              if (open && !blocked && !busy) onConfirm();
            }}
          >
            <div>{children}</div>
            {requireText !== undefined && (
              <Input
                label={<>Type <Text variant="mono" as="code">{requireText}</Text> to confirm</>}
                value={typed}
                onChange={(e) => setTyped(e.target.value)}
                autoComplete="off"
                spellCheck={false}
              />
            )}
          </form>
        </LayerDialog.Body>
        <LayerDialog.Actions dismissLabel="Cancel">
          <LayerDialog.Action
            type="submit"
            form={formId}
            variant={danger ? 'destructive' : 'primary'}
            disabled={blocked || busy}
            loading={busy}
          >
            {confirmLabel}
          </LayerDialog.Action>
        </LayerDialog.Actions>
      </LayerDialog.Content>
    </LayerDialog.Root>
  );
}
