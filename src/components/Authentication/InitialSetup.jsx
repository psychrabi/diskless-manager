import { SignupForm } from "@/components/signup-form";
import { useToastStore } from "@/store/useToastStore";
import { zodResolver } from "@hookform/resolvers/zod";
import { bootstrapAdmin } from "@/api/modules/auth";
import { useForm } from "react-hook-form";
import { useNavigate } from "react-router-dom";
import { z } from "zod";

// Define validation schema for initial admin setup
const initialSetupSchema = z
  .object({
    username: z
      .string()
      .min(3, "Username must be at least 3 characters")
      .max(50, "Username must be less than 50 characters")
      .regex(
        /^[a-zA-Z0-9_-]+$/,
        "Username can only contain alphanumeric characters, underscores, and hyphens"
      ),
    password: z
      .string()
      .min(8, "Password must be at least 8 characters")
      .regex(
        /^(?=.*[a-z])(?=.*[A-Z])(?=.*\d)/,
        "Password must contain at least one uppercase letter, one lowercase letter, and one number"
      ),
    confirmPassword: z.string().min(1, "Please confirm your password"),
  })
  .refine((data) => data.password === data.confirmPassword, {
    message: "Passwords don't match",
    path: ["confirmPassword"],
  });

const InitialSetup = () => {
  const navigate = useNavigate();
  const { error, success } = useToastStore();

  const {
    register,
    handleSubmit,
    formState: { errors, isSubmitting },
    reset,
  } = useForm({
    resolver: zodResolver(initialSetupSchema),
    defaultValues: {
      username: "",
      password: "",
      confirmPassword: "",
    },
  });

  const onSubmit = async (data) => {
    try {
      await bootstrapAdmin(data.username, data.password);

      success("Administrator created", "Sign in to complete server setup");
      navigate("/login", { replace: true });
    } catch (e) {
      console.error("Setup error:", e);
      const errorMessage = e instanceof Error ? e.message : "An unknown error occurred";
      error(
        "Setup Failed",
        errorMessage
      );
      reset({ username: data.username, password: "", confirmPassword: "" }); // Clear password fields on error
    }
  };

  return (
    <div className="flex min-h-svh items-center justify-center bg-background px-5 py-14 sm:px-10">
      <div className="ui-enter w-full max-w-[440px]">
        <SignupForm
          onSubmit={handleSubmit(onSubmit)}
          register={register}
          errors={errors}
          isSubmitting={isSubmitting}
          onLogin={() => navigate("/login")}
        />
      </div>
    </div>
  );
};

export default InitialSetup;
