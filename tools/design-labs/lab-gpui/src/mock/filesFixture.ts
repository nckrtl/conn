import mainSource from "./main.tsx?raw";
import fixturesSource from "./fixtures.ts?raw";
import logo from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/antigravity.png";

export interface FileLocation {
  path: string;
  start: number;
  end: number;
}

export interface FileSelection extends FileLocation {
  text: string;
}

const controllerPath = "app/Http/Controllers/OrderController.php";
const modelPath = "app/Models/Order.php";
const viewPath = "resources/views/orders/show.blade.php";

export const walkthroughStart: FileLocation = { path: controllerPath, start: 16, end: 20 };
export const walkthroughReveal: FileLocation = { path: viewPath, start: 8, end: 10 };
const classDefinition: FileLocation = { path: modelPath, start: 8, end: 8 };
const totalDefinition: FileLocation = { path: modelPath, start: 14, end: 17 };

export const fileSources: Record<string, string> = {
  [controllerPath]: `<?php

declare(strict_types=1);

namespace App\\Http\\Controllers;

use App\\Models\\Order;
use Illuminate\\Contracts\\View\\View;

final class OrderController extends Controller
{
    public function show(Order $order): View
    {
        $order->loadMissing('items');

        $total = $order->totalInCents();

        return view('orders.show', [
            'order' => $order,
            'total' => $total,
        ]);
    }
}
`,
  [modelPath]: `<?php

namespace App\\Models;

use Illuminate\\Database\\Eloquent\\Model;
use Illuminate\\Database\\Eloquent\\Relations\\HasMany;

final class Order extends Model
{
    public function items(): HasMany
    {
        return $this->hasMany(OrderItem::class);
    }
    public function totalInCents(): int
    {
        return (int) $this->items->sum('subtotal_cents');
    }
}
`,
  [viewPath]: `<x-app-layout>
    <article>
        <h1>Order #{{ $order->number }}</h1>

        <dl>
            <dt>Customer</dt>
            <dd>{{ $order->customer_name }}</dd>
            <dt>Total</dt>
            <dd>
                {{ number_format($total / 100, 2) }}
            </dd>
        </dl>
    </article>
</x-app-layout>
`,
  "README.md": `# Orders

A small Laravel app that shows an order and its total. It is the example project for the
*Files* walkthrough, so it stays tiny on purpose. Read the [Laravel docs](https://laravel.com/docs)
for anything it leaves out.

## Run it

1. Install the dependencies with \`composer install\`.
2. Copy \`.env.example\` to \`.env\` and set **DB_CONNECTION**.
3. Start the server:

   \`\`\`bash
   php artisan migrate --seed
   php artisan serve
   \`\`\`

4. Open **/orders/1** to see the order page.

## How totals work

Totals are stored in cents, never as floats. \`Order::totalInCents()\` adds up the line items:

\`\`\`php
public function totalInCents(): int
{
    return $this->items->sum(fn (Item $item) => $item->price_cents * $item->quantity);
}
\`\`\`

> **Note:** the view formats cents with \`Number::currency()\`. Don't divide by 100 in Blade,
> or rounding drifts on large orders.

### What an order holds

- A customer, with a name and an email address
- One or more line items
  - Each item has a price in cents and a quantity
  - Discounts are items with a negative price
- A status: ~~draft~~ or *placed*

| Column | Type | Notes |
| --- | --- | --- |
| \`number\` | integer | Shown to customers |
| \`customer_id\` | foreign key | Links to \`customers\` |
| \`total_cents\` | integer | Cached sum of the items |

## To do

- [x] Show the order total
- [x] Store prices in cents
- [ ] Email a receipt when an order is placed
- [ ] Support refunds

---

Questions? Ask in the thread, or see \`app/Models/Order.php\`.
`,
  "database/orders.csv": `number,customer,items,total_cents
1001,Ada Lovelace,3,4599
1002,Grace Hopper,1,1250
1003,Alan Turing,5,8920
1004,Katherine Johnson,2,3300
`,
  "public/welcome.html": `<!doctype html>
<html lang="en">
  <head>
    <title>Orders</title>
  </head>
  <body>
    <h1>Orders</h1>
  </body>
</html>
`,
  "mock/main.tsx": mainSource,
  "mock/fixtures.ts": fixturesSource,
};

/** Images the preview paints, by path, and files only the Browser panel shows (PDFs). */
export const fileImages: Record<string, string> = { "public/images/logo.png": logo };
export const fileDocuments = new Set(["docs/invoice.pdf"]);

export function definitionFor(path: string, token: string) {
  if (path !== controllerPath) return undefined;
  if (token === "'orders.show'") return walkthroughReveal;
  if (token === "Order") return classDefinition;
  if (token === "totalInCents") return totalDefinition;
  return undefined;
}

/** One file per icon type in pierreIcons.ts (plus a nested folder for the open state), names only. */
export const iconShowcaseFiles: readonly string[] = [
  "icon-showcase/Card.astro",
  "icon-showcase/babel.config.js",
  "icon-showcase/.bashrc",
  "icon-showcase/biome.json",
  "icon-showcase/welcome.blade.php",
  "icon-showcase/bootstrap.css",
  "icon-showcase/data.json",
  "icon-showcase/.browserslistrc",
  "icon-showcase/bun.lock",
  "icon-showcase/CLAUDE.md",
  "icon-showcase/Dockerfile",
  "icon-showcase/.eslintrc.js",
  "icon-showcase/report.csv",
  "icon-showcase/LICENSE",
  "icon-showcase/backup.tar.gz",
  "icon-showcase/Inter.woff",
  "icon-showcase/.gitignore",
  "icon-showcase/schema.graphql",
  "icon-showcase/photo.gif",
  "icon-showcase/main.c",
  "icon-showcase/engine.cpp",
  "icon-showcase/Program.cs",
  "icon-showcase/app.css",
  "icon-showcase/router.ex",
  "icon-showcase/main.go",
  "icon-showcase/index.html",
  "icon-showcase/app.js",
  "icon-showcase/app.test.js",
  "icon-showcase/Main.kt",
  "icon-showcase/guide.md",
  "icon-showcase/AppDelegate.m",
  "icon-showcase/script.py",
  "icon-showcase/Gemfile",
  "icon-showcase/main.rs",
  "icon-showcase/App.swift",
  "icon-showcase/index.ts",
  "icon-showcase/index.test.ts",
  "icon-showcase/next.config.ts",
  "icon-showcase/package.json",
  "icon-showcase/.oxlintrc.json",
  "icon-showcase/Order.php",
  "icon-showcase/pnpm-lock.yaml",
  "icon-showcase/.postcssrc",
  "icon-showcase/.prettierrc",
  "icon-showcase/Button.tsx",
  "icon-showcase/rolldown.config.js",
  "icon-showcase/theme.scss",
  "icon-showcase/database.sqlite",
  "icon-showcase/.stylelintrc",
  "icon-showcase/Counter.svelte",
  "icon-showcase/icon.svg",
  "icon-showcase/svgo.config.js",
  "icon-showcase/tailwind.config.js",
  "icon-showcase/main.tf",
  "icon-showcase/vite.config.ts",
  "icon-showcase/vitest.config.ts",
  "icon-showcase/conn.code-workspace",
  "icon-showcase/App.vue",
  "icon-showcase/module.wasm",
  "icon-showcase/webpack.config.js",
  "icon-showcase/config.yml",
  "icon-showcase/main.zig",
  "icon-showcase/data.bin",
  "icon-showcase/nested-folder/another-folder/notes.md",
];
