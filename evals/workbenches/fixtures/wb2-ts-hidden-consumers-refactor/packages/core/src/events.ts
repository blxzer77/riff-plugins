export type ChannelKind = "email" | "sms" | "webhook";

export interface NotificationEvent {
  id: string;
  userId: string;
  channel: ChannelKind;
  target: string;
  template: string;
  vars: Record<string, string>;
  priority?: "normal" | "high";
  tags?: string[];
}

export function validateEvent(event: NotificationEvent): void {
  if (!event.id || !event.id.trim()) {
    throw new Error("event.id is required");
  }
  if (!event.userId || !event.userId.trim()) {
    throw new Error("event.userId is required");
  }
  if (!event.target || !event.target.trim()) {
    throw new Error("event.target is required");
  }
}
