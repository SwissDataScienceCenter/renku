# Connect to a Renku session with SSH

If you would rather work in a Renku session from your own terminal or your
favourite IDE instead of the browser, you can connect with SSH to a running
session from your computer. Your code still runs in the session on RenkuLab,
with its compute resources and data, but you work with your local tools.

:::info

Administrators have to turn SSH access
on for each deployment. If you can't connect, ask your RenkuLab administrator
whether SSH is enabled on your deployment.

:::

While SSH access works for sessions whose environment is **built from code** (code-based environments),
global environments and custom-image environments are not supported yet.

## Prerequisites

- An SSH client on your computer.
- An SSH key pair.
- A Renku project with a session launcher that uses a code-based environment.

## 1. Add your public SSH key to Renku

1. Copy the contents of your **public** key:

   ```bash
   cat ~/.ssh/id_ed25519.pub
   ```

2. In RenkuLab, click on the **user** icon at the top right and go to the SSH keys section.
3. Click on **+** to add a new key.
4. Paste the key, give it a name (for example, `work-laptop`), and save it.
   <p class="image-container-l">
   ![image.png](./connect-to-renku-session-with-ssh-10.png)
   </p>

## 2. Create a SSH session launcher

Create a session launcher from a code-based environment, and select **ssh** as front end.
   <p class="image-container-l">
   ![image.png](./connect-to-renku-session-with-ssh-20.png)
   </p>

## 3. Launch the session and connect from your terminal

Launch the session and obtain the **session name**. You can do it either:

**Via the UI:**

<p class="image-container-l">
![image.png](./connect-to-renku-session-with-ssh-30.png)
</p>

**Or alternatively, via the Renku CLI:**

```bash
rnk session start --launcher <launcher-id>
rnk session list
```

Open your terminal and SSH into your session:

```bash
ssh <session-name>@ssh.<renku-domain>
```

where:

- `<session-name>` is the name of your running session.
- `<renku-domain>` is the domain of your RenkuLab deployment. For `renkulab.io`, the host is `ssh.renkulab.io`.

The first time you connect, SSH asks you to confirm the host key. Type `yes`.

To leave the session, type `exit`.

### Optional: add a shortcut to your SSH config

To avoid typing the full command every time, add an entry to `~/.ssh/config`:

```ssh-config
Host renku-myproject
    HostName ssh.renkulab.io
    User <session-name>
    IdentityFile ~/.ssh/id_ed25519
```

Then connect with `ssh renku-myproject`. Each new session has a new name, so
update `User` when you launch a new one.

## 4. Use your local IDE

### VS Code

1. Install the **Remote - SSH** extension.
2. Open the command palette (`Ctrl+Shift+P` / `Cmd+Shift+P`) and run
   **Remote-SSH: Connect to Host…**
3. Enter `<session-name>@ssh.<renku-domain>`, or choose the host you added to
   your SSH config.
4. Open the folder `/home/renku/work/` to see your project files.

:::note

Extensions installed in VS Code on your computer aren't installed in the
session automatically. To install them in every remote session, add their IDs
to the **Remote.SSH: Default Extensions** setting.

:::

### Other IDEs

Any IDE that supports remote development over SSH should work, for example
the JetBrains IDEs through JetBrains Gateway. Use the same host and user as
above.

## When you're done

Close the SSH connection or the VS Code window. Then **pause or shut down the
session in RenkuLab** so it doesn't keep using resources. You can do it through
the [Renku CLI](/docs/users/cli/cli-reference/) with the following command:

```bash
rnk session stop <session-id>
```
