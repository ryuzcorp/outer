// Concept B icon set: Lucide glyphs through a tiny Ilha component (same
// approach as the console islands: per-icon `IconNode` exports rendered
// with `h`, no DOM scanning, no CDN).
import { h } from "ilha";
import {
  ArrowRight,
  BookOpen,
  CalendarCheck,
  Check,
  ClipboardList,
  Clock,
  Copy,
  Database,
  Download,
  EyeOff,
  Globe,
  Heart,
  Mail,
  MessageCircle,
  Share2,
  ShieldCheck,
  Shuffle,
  Sparkles,
  Star,
  Store,
  Undo2,
  Users,
  type IconNode,
} from "lucide";

function Lucide({
  node,
  size = 18,
  label,
  cls,
}: {
  node: IconNode;
  size?: number;
  label?: string;
  cls?: string;
}) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.75"
      stroke-linecap="round"
      stroke-linejoin="round"
      role={label ? "img" : "presentation"}
      class={cls}
      aria-hidden={label ? undefined : "true"}
    >
      {node.map(([tag, attrs], i) => h(tag, { ...attrs, key: i }))}
    </svg>
  );
}

export function ArrowIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={ArrowRight} size={size} />;
}
export function BookIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={BookOpen} size={size} />;
}
export function CalendarIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={CalendarCheck} size={size} />;
}
export function CheckIcon({ size = 16 }: { size?: number }) {
  return <Lucide node={Check} size={size} />;
}
export function ClipboardIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={ClipboardList} size={size} />;
}
export function ClockIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Clock} size={size} />;
}
export function CopyIcon({ size = 16 }: { size?: number }) {
  return <Lucide node={Copy} size={size} />;
}
export function DatabaseIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Database} size={size} />;
}
export function DownloadIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Download} size={size} />;
}
export function EyeOffIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={EyeOff} size={size} />;
}
export function GlobeIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Globe} size={size} />;
}
export function HeartIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Heart} size={size} />;
}
export function MailIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Mail} size={size} />;
}
export function MessageIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={MessageCircle} size={size} />;
}
export function ShareIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Share2} size={size} />;
}
export function ShieldIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={ShieldCheck} size={size} />;
}
export function ShuffleIcon({ size = 16 }: { size?: number }) {
  return <Lucide node={Shuffle} size={size} />;
}
export function SparkleIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Sparkles} size={size} />;
}
export function StarIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Star} size={size} />;
}
export function StoreIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Store} size={size} />;
}
export function UndoIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Undo2} size={size} />;
}
export function UsersIcon({ size = 18 }: { size?: number }) {
  return <Lucide node={Users} size={size} />;
}
