import { cn } from "@/lib/utils";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader } from "@/components/ui/card";
import { Field, FieldError, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Spinner } from "@/components/ui/spinner";

// Adapted from shadcn login-03 for the server's username/password authentication.
export function LoginForm({ className, onSubmit, register, errors, isSubmitting, canBootstrap, onCreateAdmin }) {
  return (
    <Card className={cn("w-full border-border bg-card", className)}>
      <CardHeader className="gap-2 bg-transparent px-6 pt-6 text-left">
        <h1 className="text-3xl leading-tight font-[650] tracking-[-0.035em] text-balance">Welcome back</h1>
        <CardDescription className="text-sm leading-6">Sign in to manage your diskless boot server.</CardDescription>
      </CardHeader>
      <CardContent className="px-6 pb-6">
        <form onSubmit={onSubmit} className="space-y-1">
          <FieldGroup>
            <Field data-invalid={!!errors.username}>
              <FieldLabel htmlFor="username">Username</FieldLabel>
              <Input id="username" autoComplete="username" placeholder="Enter your username" className="h-11 rounded-md bg-background" aria-invalid={!!errors.username} aria-describedby={errors.username ? "username-error" : undefined} disabled={isSubmitting} {...register("username")} />
              <FieldError id="username-error">{errors.username?.message}</FieldError>
            </Field>
            <Field data-invalid={!!errors.password}>
              <FieldLabel htmlFor="password">Password</FieldLabel>
              <Input id="password" type="password" autoComplete="current-password" placeholder="Enter your password" className="h-11 rounded-md bg-background" aria-invalid={!!errors.password} aria-describedby={errors.password ? "password-error" : undefined} disabled={isSubmitting} {...register("password")} />
              <FieldError id="password-error">{errors.password?.message}</FieldError>
            </Field>
            <Field>
              <Button type="submit" className="h-11 w-full" disabled={isSubmitting}>
                {isSubmitting && <Spinner />}
                {isSubmitting ? "Signing in…" : "Sign in"}
              </Button>
            </Field>
            {canBootstrap && (
              <Field className="border-t border-border/70 pt-5">
                <p className="text-center text-sm text-muted-foreground">No administrator account exists yet.</p>
                <Button type="button" variant="outline" className="h-11" onClick={onCreateAdmin} disabled={isSubmitting}>Create your first admin account</Button>
              </Field>
            )}
          </FieldGroup>
        </form>
      </CardContent>
    </Card>
  );
}
