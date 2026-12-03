import { getRandomString, getUserData } from "../../support/commands/general";
import { User } from "../../support/types/user";
import {
  createProjectIfMissingV2,
  deleteProject,
} from "../../support/utils/projects";
import {
  createSessionLauncher,
  deleteSessionLauncher,
  deleteSessionsForProject,
} from "../../support/utils/sessions";
import { login } from "../../support/utils/general";

const sessionId = ["session-launchers", getRandomString()];

describe("Session Launchers", () => {
  const projectName = `project-for-session-launcher-tests-${getRandomString()}`;
  let projectId: string;
  const sessionImage = "alpine:latest";
  const sessionUrl = "/test";
  let sessionLauncherName: string;

  before(() => {
    login(sessionId);

    getUserData().then((user: User) => {
      createProjectIfMissingV2({
        name: projectName,
        namespace: user.username,
        slug: projectName,
      }).then((response) => {
        projectId = response.body.id;
      });
    });
  });

  beforeEach(() => {
    login(sessionId);
    sessionLauncherName = `session-launcher-${getRandomString()}`;
  });

  after(() => {
    // Delete all project's sessions
    deleteSessionsForProject(projectId);
    deleteProject(projectId);
  });

  it("Add and delete a session launcher in the project's sessions list", () => {
    const sessionArgs = '["/entrypoint.sh"]';
    const sessionCommand = '["bash"]';
    const sessionGid = "100";
    const sessionMountDirectory = "/home/ubuntu/work";
    const sessionPort = "8888";
    const sessionUid = "1000";
    const sessionWorkingDirectory = "/home/ubuntu/work";

    // Add session environment
    cy.visitProjectByName(projectName);
    cy.getDataCy("add-launcher").click();
    cy.getDataCy("launcher-type-selector-modal").should("be.visible");
    cy.getDataCy("launcher-option-session").click();
    // Wait for the chooser modal to be fully closed: when it closes, reactstrap
    // moves focus back to the "add-launcher" button, which would otherwise
    // steal focus while we type into the image input.
    cy.getDataCy("launcher-type-selector-modal").should("not.exist");
    cy.getDataCy("environment-kind-custom").click();
    cy.getDataCy("custom-image-input")
      .should("be.empty")
      .type(sessionImage)
      .should("have.value", sessionImage);

    cy.getDataCy("session-launcher-field-args")
      .clear()
      .type(sessionArgs, { parseSpecialCharSequences: false });
    cy.getDataCy("session-launcher-field-command").clear().type(sessionCommand);
    cy.getDataCy("session-launcher-field-default_url").clear().type(sessionUrl);
    cy.getDataCy("session-launcher-field-gid").clear().type(sessionGid);
    cy.getDataCy("session-launcher-field-mount_directory")
      .clear()
      .type(sessionMountDirectory);
    cy.getDataCy("session-launcher-field-port").clear().type(sessionPort);
    cy.getDataCy("session-launcher-field-uid").clear().type(sessionUid);
    cy.getDataCy("session-launcher-field-working_directory")
      .clear()
      .type(sessionWorkingDirectory);

    cy.getDataCy("next-launcher-button").click();
    cy.getDataCy("launcher-name-input")
      .should("be.empty")
      .type(sessionLauncherName);
    // Explicitly select a resource class: the selector displays the default
    // class, but the form value is not reliably populated with it, and
    // submitting without a resource class crashes the UI. Any class will do,
    // so pick the first enabled one instead of relying on a class name.
    cy.get("#addSessionResourceClass").click();
    cy.get('[role="option"]:not([aria-disabled="true"])')
      .filter(":visible")
      .first()
      .click();
    cy.getDataCy("add-launcher-button").click();
    cy.getDataCy("session-launcher-creation-success").should("be.visible");
    cy.getDataCy("close-cancel-button").click();

    // Verify session launcher was created
    cy.visitProjectByName(projectName);
    cy.getDataCy("sessions-box")
      .contains("[data-cy=session-launcher-item]", sessionLauncherName)
      .should("be.visible");

    // Click on the session launcher to open the properties view
    cy.getDataCy("sessions-box")
      .contains("[data-cy=session-launcher-item]", sessionLauncherName)
      .click();

    // Verify the session launcher properties are displayed correctly
    cy.getDataCy("session-view-args").contains(sessionArgs);
    cy.getDataCy("session-view-command").contains(sessionCommand);
    cy.getDataCy("session-view-default-url").contains(sessionUrl);
    cy.getDataCy("session-view-gid").contains(sessionGid);
    cy.getDataCy("session-view-mount-directory").contains(
      sessionMountDirectory,
    );
    cy.getDataCy("session-view-port").contains(sessionPort);
    cy.getDataCy("session-launcher-title").should("be.visible");
    cy.getDataCy("session-view-uid").contains(sessionUid);
    cy.getDataCy("session-view-working-directory").contains(
      sessionWorkingDirectory,
    );

    // Delete session launcher from the list
    cy.visitProjectByName(projectName);
    cy.getDataCy("sessions-box")
      .contains("[data-cy=session-launcher-item]", sessionLauncherName)
      .find("[data-cy=button-with-menu-dropdown]")
      .click();
    cy.getDataCy("session-launcher-menu-delete").click();
    cy.getDataCy("delete-session-launcher-title").should("be.visible");
    cy.getDataCy("delete-session-launcher-button").click();

    // Verify session launcher was deleted
    cy.visitProjectByName(projectName);
    cy.getDataCy("sessions-box")
      .contains("[data-cy=session-launcher-item]", sessionLauncherName)
      .should("not.exist");
  });

  it("And and delete a session launcher in properties view", () => {
    // Add session environment
    cy.visitProjectByName(projectName);
    cy.getDataCy("add-launcher").click();
    cy.getDataCy("launcher-type-selector-modal").should("be.visible");
    cy.getDataCy("launcher-option-session").click();
    // See comment in the previous test
    cy.getDataCy("launcher-type-selector-modal").should("not.exist");
    cy.getDataCy("environment-kind-custom").click();
    cy.getDataCy("custom-image-input")
      .should("be.empty")
      .type(sessionImage)
      .should("have.value", sessionImage);
    cy.getDataCy("session-launcher-field-default_url").clear().type(sessionUrl);
    cy.getDataCy("next-launcher-button").click();
    cy.getDataCy("launcher-name-input")
      .should("be.empty")
      .type(sessionLauncherName);
    // Explicitly select a resource class: the selector displays the default
    // class, but the form value is not reliably populated with it, and
    // submitting without a resource class crashes the UI. Any class will do,
    // so pick the first enabled one instead of relying on a class name.
    cy.get("#addSessionResourceClass").click();
    cy.get('[role="option"]:not([aria-disabled="true"])')
      .filter(":visible")
      .first()
      .click();
    cy.getDataCy("add-launcher-button").click();
    cy.getDataCy("session-launcher-creation-success").should("be.visible");
    cy.getDataCy("close-cancel-button").click();

    // Click on the session launcher to open the properties view
    cy.visitProjectByName(projectName);
    cy.getDataCy("sessions-box")
      .contains("[data-cy=session-launcher-item]", sessionLauncherName)
      .should("be.visible")
      .click();

    // Delete session launcher from the properties view
    cy.getDataCy("session-launcher-title").should("be.visible");
    cy.getDataCy("session-launcher-menu-dropdown").click();
    cy.getDataCy("session-view-menu-delete").click();
    cy.getDataCy("delete-session-launcher-title").should("be.visible");
    cy.getDataCy("delete-session-launcher-button").click();

    // Verify session launcher is deleted
    cy.visitProjectByName(projectName);
    cy.getDataCy("sessions-box")
      .contains("[data-cy=session-launcher-item]", sessionLauncherName)
      .should("not.exist");
  });

  describe("With an existing session launcher", () => {
    let sessionLauncherId: string;

    beforeEach(() => {
      createSessionLauncher(projectId, sessionLauncherName, {
        container_image: sessionImage,
        default_url: sessionUrl,
      }).then((response) => {
        sessionLauncherId = response.body.id;
      });
    });

    afterEach(() => {
      deleteSessionLauncher(sessionLauncherId);
    });

    it("Edit session launcher", () => {
      const newName = `${sessionLauncherName} edited`;

      // Click on the session launcher to open the properties view
      cy.visitProjectByName(projectName);
      cy.getDataCy("sessions-box")
        .contains("[data-cy=session-launcher-item]", sessionLauncherName)
        .click();

      // Edit session launcher
      cy.getDataCy("session-view-menu-edit").click();
      cy.getDataCy("edit-session-name")
        .should("have.value", sessionLauncherName)
        .clear()
        .type(newName);
      cy.getDataCy("edit-session-button").click();
      cy.getDataCy("session-launcher-update-success").should("be.visible");
      cy.getDataCy("close-cancel-button").click();

      // Verify session launcher is edited
      cy.visitProjectByName(projectName);
      cy.getDataCy("sessions-box").contains(
        "[data-cy=session-launcher-item]",
        newName,
      );
    });

    it("Edit session launcher container image", () => {
      const newImage = "ubuntu:latest";

      // Click on the session launcher to open the properties view
      cy.visitProjectByName(projectName);
      cy.getDataCy("sessions-box")
        .contains("[data-cy=session-launcher-item]", sessionLauncherName)
        .click();

      // Click modify session environment button
      cy.getDataCy("session-view-modify-session-environment-button").click();

      // Clear and update the container image
      cy.getDataCy("custom-image-input")
        .should("have.value", sessionImage)
        .clear()
        .type(newImage);

      cy.getDataCy("edit-session-button").click();
      cy.getDataCy("session-launcher-update-success").should("be.visible");
      cy.getDataCy("close-cancel-button").click();

      // Verify the image was updated in the properties view
      cy.visitProjectByName(projectName);
      cy.getDataCy("sessions-box")
        .contains("[data-cy=session-launcher-item]", sessionLauncherName)
        .click();

      // Verify the container image is displayed correctly
      cy.getDataCy("session-view-session-environment-image").should(
        "contain",
        newImage,
      );
    });

    it("Edit session launcher resource class", () => {
      // Click on the session launcher to open the properties view
      cy.visitProjectByName(projectName);
      cy.getDataCy("sessions-box")
        .contains("[data-cy=session-launcher-item]", sessionLauncherName)
        .click();

      // Open edit resource class dialog
      cy.getDataCy("session-launcher-title").should("be.visible");
      cy.getDataCy("session-view-resource-class-edit-button").click();

      // Wait for the dialog to open
      cy.getDataCy("set-resource-class-header").should("be.visible");

      // Open the resource class dropdown
      cy.get("#addSessionResourceClass").click();

      // Select the "medium" resource class option
      cy.get('[role="option"]').contains("medium").filter(":visible").click();

      // Modify resource class button should be enabled
      cy.getDataCy("set-resource-class-submit-button")
        .should("not.be.disabled")
        .click();

      // Verify success message appears
      cy.getDataCy("set-resource-class-success-alert").should("be.visible");

      // Close the dialog
      cy.getDataCy("set-resource-class-cancel-button").click();

      // Click on the session launcher to open the properties view
      cy.visitProjectByName(projectName);
      cy.getDataCy("sessions-box")
        .contains("[data-cy=session-launcher-item]", sessionLauncherName)
        .click();

      // Scroll to the Default Resource Class section
      cy.getDataCy("session-view-resource-class-heading")
        .scrollIntoView()
        .should("be.visible");

      // Verify the resource class was changed in the session launcher view
      cy.getDataCy("session-view-resource-class-description")
        .should("be.visible")
        .and("contain", "medium class from default pool");
    });
  });
});
